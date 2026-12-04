---
status: shipped
opened: 2026-12-04
updated: 2026-12-04
task: AB-131
branch: task/ab-131
prs: [60]
---
# A FIFO in the git info directory held a supervisor in finishing

## Goal

A worker that replaces `<git-common-dir>/info/attributes` or `info/exclude`
with a FIFO must not hold its supervisor in `finishing` (found in the AB-126
review, see `2026-12-04-supervisor-stuck-in-finishing.md`).

## What landed

- `read_watched_file` and `non_regular_watched_file`
  (`crates/autobahn-client/src/shared_state.rs`): open with
  `O_RDONLY | O_NONBLOCK | O_CLOEXEC`, following symlinks, `fstat` the open fd
  and read only a regular file. `Snapshot::take` records anything else in
  `Snapshot.warnings` and leaves it out of `entries`.
- `after_worker` (`crates/autobahn-client/src/supervisor.rs`) checks both files
  before any git command. If one is not a regular file it skips
  `gc::cache_dirs_warning`, the snapshot comparison, `dispatch::finish`, the
  worktree diff and the git part of `gc::clean_scratch` (`use_git`), and ends
  the job failed through the existing `FinishFail::BeforePush` path, which keeps
  the worktree. The error names the file.

## Decisions

- Check first and fail, instead of fixing `Snapshot::take` alone: with only
  that fix the reviewer's end-to-end run was still `Running` after 1501 s
  (`git status --porcelain=v1 -z --untracked-files=all timed out after 300s`),
  because each git command waits out its own 300 s timeout.
- The FIFO is not moved or deleted: `.git` belongs to the user's main
  repository.
- `O_NONBLOCK` without `O_NOFOLLOW`: a symlinked `info/exclude` (for example
  into dotfiles) was followed before and still is.

## Ruled out

- Relying on the 300 s git timeouts: several run in sequence.
- Moving the FIFO aside: changes the user's repository. Reopen if owners ask
  for self-healing.

## Not covered

Other files git reads that a worker could replace with a FIFO (`config`,
hooks, `info/sparse-checkout`) are not checked. The hourly `gc` sweep runs
git in a kept worktree and was not changed. I did not test either.

The round-2 review found more paths that run git without the check: the
stop path (`stop()`, run on cancel or signal), recovery, and the gc sweep.
It also found that an unreadable `info/exclude` (EACCES) or a directory
there now fails the job, where before it counted as absent. All four are
AB-134.

## Verification

Dispatch tests `a_fifo_at_git_info_attributes_fails_the_job` and
`a_fifo_at_git_info_exclude_fails_the_job` (each ends within 60 s or fails at
`recv_timeout`); unit tests in `shared_state.rs`. Mutations, each seen red:
removing the pre-git check fails both dispatch tests (about 51 s each);
restoring `std::fs::read` in `Snapshot::take` fails three unit tests at their
10 s timeout; adding `O_NOFOLLOW` fails the symlink-to-regular and
symlink-to-FIFO tests.
