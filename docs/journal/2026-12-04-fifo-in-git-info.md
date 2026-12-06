---
status: shipped
opened: 2026-12-04
updated: 2026-12-05
task: AB-131
branch: task/ab-131
prs: [60, 63]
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
hooks, `info/sparse-checkout`) are not checked. Dispatch time is not checked.

## Follow-up (AB-134)

The round-2 review found paths that ran git without the check, and that an
unreadable `info/exclude` (EACCES) or a directory there failed the job where
before it counted as absent. AB-134 changed:

- The stop path (`stop()` in `supervisor.rs`), recovery (`recovery_handoff`,
  `build_recovered_attempt`, `finish_attempt`) and the gc sweep
  (`gc::sweep_job`) now check first (`Sup::check_git_blocked`,
  `gc::blocked_git_in`) and run no git command when a watched file blocks. The
  stop path says so in the job's error, recovery in its handoff, the sweep in
  its kept item. The sweep finds the common directory without git
  (`gc::worktree_common_dir`).
- Only a FIFO, or a character or block device (symlinks followed) is
  blocking. A socket's open fails at once (EOPNOTSUPP), so it is unreadable,
  not blocking. `read_watched_file` returns `WatchedErr::Blocks` for those and
  `WatchedErr::Unreadable` for the rest, which is a warning. The function
  `non_regular_watched_file` is now `blocking_watched_file`.
- The `bounded` test helper reports a panicking test body as a panic.
  The dispatch tests also assert that the worktree is kept and the FIFO is
  untouched.

Round 2 of AB-134 found that the check itself could block: `worktree_common_dir`
read `commondir` with `read_to_string`, so a FIFO there hung the stop path,
recovery and the sweep. It also missed a `.git` that is a symlink to a
directory. `worktree_common_dir` now returns `CommonDir::{Path, Blocked,
Unknown}`, reads `.git` and `commondir` with `read_watched_file`, and follows
the symlink. The stop path's release handoff is written after the check and
says no git ran.

Not covered: the sweep's `finish_partial_removal` (worktree already gone) runs
git in the main repository and does not check. A reviewer ran its git commands
against a FIFO at `info/exclude` and at `info/attributes` on git 2.54 and none
blocked.

## Verification

Dispatch tests `a_fifo_at_git_info_attributes_fails_the_job` and
`a_fifo_at_git_info_exclude_fails_the_job` (each ends within 60 s or fails at
`recv_timeout`); unit tests in `shared_state.rs`. Mutations, each seen red:
removing the pre-git check fails both dispatch tests (about 51 s each);
restoring `std::fs::read` in `Snapshot::take` fails three unit tests at their
10 s timeout; adding `O_NOFOLLOW` fails the symlink-to-regular and
symlink-to-FIFO tests.

AB-134 tests: `a_sigterm_with_a_fifo_at_git_info_runs_no_git`
(`tests/supervisor.rs`), `gc_keeps_a_worktree_with_a_fifo_in_its_git_info_without_running_git`,
`an_unreadable_git_info_exclude_warns_and_the_job_succeeds`
(`tests/dispatch.rs`) and unit tests in `shared_state.rs`. Mutations, each seen
red: no check on the stop path (job stays `stopping`, 56 s); no check in the
sweep (no return in 10 s); open errors treated as blocking (mode 000 tests
fail); a FIFO treated as non-blocking (both FIFO dispatch tests and two unit
tests fail).

Round 2 tests: `gc_keeps_a_worktree_with_a_fifo_at_commondir_without_blocking`
and `gc_keeps_a_worktree_with_a_symlinked_dot_git_and_a_fifo_without_running_git`
(`tests/supervisor.rs`), `the_recovery_no_git_note_has_no_run_of_spaces`, and the
handoff assertions in `a_sigterm_with_a_fifo_at_git_info_runs_no_git`.
Mutations, each seen red: `read_to_string` for `commondir` (sweep does not
return in 10 s); `symlink_metadata` for the `.git` directory test (same).
