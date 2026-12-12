---
status: shipped
opened: 2026-12-11
updated: 2026-12-11
task: AB-185
branch: task/ab-185
prs: []
---
# Prune uploaded jobs' directories

## Goal

`~/.local/state/autobahn/jobs` on the owner's Mac held 1,415 job directories,
8.6 GiB, on 2026-12-11 (`du -sh`; the task, AB-185, counted 1,413 and 7.5G
the day before). The AB-120 sweep (`2026-12-03-job-dir-gc.md`) removes a
job directory only after `job_dir_retention_days` (14), and the oldest
directory was from 2026-11-27, so the sweep had removed none. Its dry run
with 0.1.25 would have removed 108 KiB. Remove what the server already
holds sooner, without removing anything a running job, a pending upload or
a person still needs.

## What the state directory held

Measured with `du -sk` and a script over `supervisors/*/state.json`, 2026-12-11:

- 37 worktrees, 4.9 GiB. Three git-ignored cargo target directories
  (`target-clippy/`, `target-cross-clippy/` twice) held 3.6 GiB of it.
  `[gc] build_dirs` names only `target`, `node_modules` and `.venv`, and the
  AB-120 `CACHEDIR.TAG` rule covers untracked directories only, so these
  stayed. Each sat in a worktree kept for commits on no remote, which rule 5
  never removes.
- `*/trajectory`: 1.3 GiB.
- 1,053 control directories: 966 `done`/`succeeded` and 69 `done`/`failed`
  with an attempt id, 14 `done`/`failed` without one, 4 running. None had a
  pending attempt or release file. None had a warning saying the trajectory
  was left out of the attempt.
- 362 job directories with no control directory (clients from before the
  supervisors).

## What shipped

- `gc.rs` rule 7: a done job counts as uploaded when `state.json` has
  `job.attempt`, no `attempt.pending.json` or `release.pending.json` exists,
  no warning contains `dispatch::TRAJECTORY_LEFT_OUT`, and its handoff has
  no park line (`experiment::parked_experiments`). Rule 6 removes an
  uploaded job's directory after `[gc] uploaded_retention_days` (default 1)
  instead of `job_dir_retention_days`. While the worktree is kept, rule 4
  removes `gc::UPLOADED` (`trajectory/`, `worker.log`, `prompt.txt`) and
  leaves `hooks/` and `hooks.gitconfig`, which git in the worktree uses.
- `gc::ignored_cache_dirs`: directories `git status --porcelain
  --ignored=matching --untracked-files=normal` lists as `!!`, with cargo's
  `CACHEDIR.TAG` directly inside and no tracked file. Removed at a job's end
  and by the sweep, with the other build output.
- `dispatch::TRAJECTORY_LEFT_OUT`: the six warnings that say the trajectory
  was not uploaded now start with this constant, which rule 7 matches on.
- `config.rs` `GcConfig::uploaded_retention_days`.
- docs/design.md "Job directories", README, CHANGELOG.

## Decisions (and why)

- Extend the AB-120 sweep instead of adding a `prune` subcommand. The sweep
  already has the locking, the in-use check, the pending-file check, the
  dry run with sizes (`autobahn-client gc --dry-run`), and runs at client
  start and hourly in the MCP server (never in a dispatched worker's
  client). A second entry point would duplicate those checks. `complete`
  does not prune either: the hourly sweep reaches the job within an hour of
  `uploaded_retention_days`.
- When a job is prunable: the job record shows the attempt uploaded and
  nothing pending, not the task's state on the server. The sweep and
  `gc --dry-run` run without a server connection, and the local files are
  redundant once the server has the attempt whatever the task's state. A
  task still in review loses nothing the review reads: the attempt, its
  diff and the handoff are on the server, and the worktree follows its own
  rule 5.
- One day, not zero: a lead looking at a failed job soon after it ends can
  still read `worker.log` locally. 0 is allowed in the config.
- Trajectory left out of the attempt (too large, not UTF-8, unreadable):
  the server has the usage but not the trajectory, so the job keeps the
  14-day retention. The check is on the warning text, so the text is a
  constant used by both the producer (`dispatch.rs`) and the check.
- Parked jobs keep the 14-day retention. The experiment resume loop reads
  the parked handoff from the server, not the job directory
  (`experiment.rs`, `Backend::parked`), so nothing breaks if a parked job's
  directory goes; the task asked for it to be kept, and the cost is small.
- What is kept: the control directory `supervisors/<id>/` (`state.json`,
  `spec.json`, `supervisor.log`, a few KB), as before. `job_status` and
  `notices` read it, so an old job id can still be looked up. Its `log` and
  `worktree` fields then name paths that are gone.
- A worktree with an uncommitted change or a commit on no remote: leave it
  and report it, as AB-120 does (the `gc: worktree` job warning, and a `kept`
  line in `gc`'s output). Not archived and deleted. Reasons:
  - After the ignored cargo directories go, the worktrees left on this Mac
    hold about 1.2 GiB: the 26 kept for work and the 4 not yet checked, as
    sized in the dry run below, less the 3.6 GiB of target directories.
    Most of the 4.9 GiB was build output, not work.
  - A `git diff` in the job record loses commits on no remote, which is the
    commonest reason a worktree is kept here (24 of the 26 kept for work;
    the other 2 have uncommitted files). Capturing those
    needs a `git bundle` of the commits plus a commit object of the
    uncommitted files; `git add` of untracked files writes objects into the
    shared repository, and an untracked tree can be large (AB-120 found a
    15.4 GiB `target-poll/` that is untracked and not ignored).
  - Archiving and deleting turns a kept worktree into a file someone must
    know to restore from. The report names each kept worktree and why.

## Ruled out

- Querying the server for the task's state before pruning: needs a token
  in `gc --dry-run` and makes the sweep fail when the server is down, for
  no file the prune would otherwise keep. Reopen if a local file turns out
  to be needed while a task is in review.
- Archiving kept worktrees (`git bundle` plus a status record) and deleting
  them: see above. Reopen if kept worktrees, after build output, grow past a
  few GiB on one machine.
- Pruning the 362 directories with no control directory early: nothing
  local says whether their attempt was uploaded. They keep rule 6's 14 days
  from their last activity; the oldest is from 2026-11-27, so they go within
  days of this change.

## Verification

- Tests in `crates/autobahn-client/tests/supervisor.rs`:
  `gc_prunes_an_uploaded_job_after_its_retention`,
  `gc_keeps_an_uploaded_jobs_files_it_cannot_prove_are_on_the_server`
  (pending attempt, no attempt id, trajectory left out, parked, and a
  control that is removed at the same age),
  `gc_prunes_an_uploaded_jobs_files_but_keeps_a_worktree_with_changes`,
  `gc_leaves_running_and_queued_jobs_alone_with_no_uploaded_retention`,
  `gc_dry_run_lists_uploaded_job_dirs_with_their_size`,
  `gc_removes_an_ignored_cargo_target_dir_from_a_kept_worktree`.
  `gc_never_removes_a_worktree_with_unpushed_work` and
  `gc_checks_the_remote_itself_before_removing_a_worktree` now allow the
  uploaded files to go at 30 days and still require the worktree to stay.
- Mutations of `gc.rs`, each run against its test, all turned it red:
  uploaded retention never used; pending file ignored; attempt id ignored;
  left-out warning ignored; park lines ignored; rule 1's phase check
  removed; rule 1 skipping queued jobs only; rule 6 removing a directory
  whose worktree holds work; ignored cache directories not collected; the
  `CACHEDIR.TAG` check dropped for ignored directories; a dry run removing
  the job directory.
- `autobahn-client gc --dry-run` built from this branch, against
  `~/.local/state/autobahn` with the owner's client.toml (no `[gc]` table,
  so the defaults), 2026-12-11: would remove 926 paths, 4.5 GiB. 845 whole
  job directories (0.87 GiB), the uploaded files of 78 jobs whose worktree
  is kept (0.03 GiB), and 3 ignored cargo target directories (3.6 GiB).
  It kept 41 paths: 26 worktrees with work (24 with commits on no remote, 2
  with uncommitted files), 5 branches that moved off the job's commit, 4
  job directories whose worktree rule 5 has not checked yet, 2 directories
  in use by a process, and 4 running jobs. Nothing was deleted.

## Left to do

- The 362 directories with no control directory go by rule 6 alone.
- Two done job directories were kept as "in use" by about 40 processes
  each, many of them listed for both. Not investigated.
