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
  no warning contains `dispatch::TRAJECTORY_LEFT_OUT`, `trajectory/` holds
  only top-level regular files (only `stdout.jsonl` with
  `trajectory_stdout`), and the job did not park its task (no park line in
  the handoff, no `dispatch::PARK_NOTE` warning). After `[gc]
  uploaded_retention_days` (default 1), rule 4 removes `gc::UPLOADED`
  (`trajectory/`, `prompt.txt`), and rule 6 removes the whole directory if
  `worker.log` is absent or empty and the worktree is gone. `worker.log`,
  `hooks/` and `hooks.gitconfig` otherwise stay to `job_dir_retention_days`.
  While a job branch a partial removal left still has its record, rule 6
  waits for `worktree_retention_days` so rule 5 checks the branch.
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
  `gc --dry-run` run without a server connection, and the server has the
  attempt's `prompt` and `trajectory` whatever the task's state. A
  task still in review loses nothing the review reads: the attempt, its
  diff and the handoff are on the server, and the worktree follows its own
  rule 5.
- One day, not zero: a lead looking at a job soon after it ends can still
  read its local trajectory. 0 is allowed in the config.
- `worker.log` is not on the server. The attempt's handoff ends with an
  8 KiB tail of it only when the worker wrote no handoff (`handoff_body` in
  `dispatch.rs`), and for a worker without `trajectory_stdout` it is the
  whole stdout. The lead decided it keeps `job_dir_retention_days` (14).
  Of the two ways to do that, an uploaded job's whole directory goes at
  `uploaded_retention_days` only when `worker.log` is absent or empty;
  otherwise `trajectory/` and `prompt.txt` go then and the directory at
  14 days. The other way, removing everything but `worker.log` at one day,
  was not taken: it leaves a third state of job directory (only a log) for
  every other rule to handle, for little space. On the owner's Mac on
  2026-12-11, 391 of 1,416 job directories had a non-empty `worker.log`,
  1.5 MiB of logs in all, and `hooks/` in all 1,416 took 62 MiB (`du`), so
  the directories kept by this choice hold a few tens of MiB.
- `trajectory/` beyond what the attempt uploads (`list_trajectory_files`
  takes top-level regular files; with `trajectory_stdout`, `stdout.jsonl`
  only): the job does not count as uploaded, rather than removing only
  the uploaded files. No job directory on the owner's Mac had such a
  trajectory on 2026-12-11 (no non-file entry in any `trajectory/`, and no
  `trajectory/` with `stdout.jsonl` and another file), so the simpler rule
  costs nothing measured. Reopen if workers start writing subdirectories
  there.
- Rule 6 against rule 5: the review of 883fb11 found that an uploaded job
  whose worktree was gone but whose branch a partial removal left lost its
  directory at day 1, before rule 5 (from day 3) checked the branch; after
  that nothing reported the branch or its record. Rule 6 now waits for
  `worktree_retention_days` in that case only (the branch exists with its
  `autobahn-job-branches` record), and the sweep reports the directory as
  kept. A succeeded job's record is removed at its end, so its directory
  still goes at day 1.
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
  (pending attempt, no attempt id, trajectory left out, parked by the
  handoff, parked by the warning only, and a control that is removed at
  the same age),
  `gc_keeps_an_uploaded_job_until_its_left_branch_is_checked`,
  `gc_keeps_an_uploaded_jobs_worker_log_until_job_dir_retention`,
  `gc_keeps_a_trajectory_with_files_the_attempt_did_not_upload`,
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
  the job directory. After the review fixes, each turned red: the
  left-branch wait disabled (`..._left_branch_is_checked`); `worker.log`
  back in `UPLOADED` (`..._worker_log_until_job_dir_retention` and
  `..._keeps_a_worktree_with_changes`); the empty-log condition dropped
  from rule 6 (`..._worker_log_...`); `trajectory_uploaded` always true,
  and its `trajectory_stdout` condition dropped
  (`..._files_the_attempt_did_not_upload`); the `PARK_NOTE` warning
  ignored (`..._cannot_prove_are_on_the_server`).
- `autobahn-client gc --dry-run` built from this branch, against
  `~/.local/state/autobahn` with the owner's client.toml (no `[gc]` table,
  so the defaults), 2026-12-11, at 883fb11: would remove 926 paths,
  4.5 GiB. 845 whole job directories (0.87 GiB), the uploaded files of 78
  jobs whose worktree is kept (0.03 GiB), and 3 ignored cargo target
  directories (3.6 GiB). It kept 41 paths: 26 worktrees with work (24 with
  commits on no remote, 2 with uncommitted files), 5 branches that moved
  off the job's commit, 4 job directories whose worktree rule 5 has not
  checked yet, 2 directories in use by a process, and 4 running jobs.
  Nothing was deleted.
- The same dry run after the review fixes, 2026-12-11, 1,416 job
  directories: would remove 1,191 paths, 4.5 GiB. 554 whole job
  directories (0.435 GiB), `trajectory/` of 317 jobs (0.442 GiB) and their
  `prompt.txt` (3 MiB), and the 3 ignored cargo target directories
  (3.609 GiB). The space from job files is about the same as at 883fb11
  (0.88 GiB against 0.90 GiB); about 290 directories now stay for their
  `worker.log`. It kept 36 paths: 26 worktrees with work (9 with commits
  on no remote as `git ls-remote` reads it, 3.30 GiB; 17 with uncommitted
  paths and commits on no remote, 0.50 GiB), 5
  branches that moved off the job's commit, 2 job directories whose
  worktree rule 5 has not checked yet, and 3 running jobs. None was kept
  for a left branch. Nothing was deleted.

## Left to do

- The 362 directories with no control directory go by rule 6 alone.
- Two done job directories were kept as "in use" by about 40 processes
  each at 883fb11. The review of 883fb11 found these match `lsof -d cwd`:
  worker `bash` loops left running after their jobs finished. The lead is
  filing that as a separate task; the sweep's in-use check is correct to
  keep them. They were not in use in the later dry run.
