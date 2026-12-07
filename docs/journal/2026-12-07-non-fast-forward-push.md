---
status: shipped
opened: 2026-12-07
updated: 2026-12-07
task: AB-23
branch: task/ab-23
prs: []
---
# Dispatch: push a head that does not fast-forward its task branch

## Goal

A job whose worker rewrote its branch (rebased onto a moved default branch)
had its push rejected as a non-fast-forward and was recorded as failed with
the handoff's code left at the base, although the work succeeded. Per the
AB-23 task body this happened for AB-22 and AB-24 on 2026-11-28 and for AB-96
(job 6b170158-11687-0-53a7e32e) on 2026-12-07; each time the commit was pushed
by hand. The task also asked that a dispatch after a failed `finish` start
from the last pushed commit rather than the default branch.

## What shipped

- `crates/autobahn-client/src/dispatch.rs`: `choose_push` and `PushPlan`.
  `finish` reads the remote task branch with `ls-remote` and pushes a plain
  fast-forward (branch absent or an ancestor of the head), replaces the branch
  with `--force-with-lease=refs/heads/<branch>:<base commit>` (branch still at
  the job's base commit), or pushes to the side branch `<branch>-<job id>`
  (branch moved during the job). `FinishFail::Push` carries the target pushed
  to; `finish` returns `Finished` with a `push_note` for the job's warnings.
- `crates/autobahn-client/src/git.rs`: `push_no_verify_lease`,
  `remote_branch_commit`.
- `crates/autobahn-client/src/supervisor.rs`: passes the base commit and side
  branch name to `finish`; the failure path checks and names the target the
  push went to; `recovery_handoff` checks the side branch when the task branch
  does not have the head; `side_branch_name` shared with the stop path.
- The failure handoff already carried `base_code` (the handoff code the job
  was dispatched from) before this change (`supervisor.rs`, the "could not be
  pushed" fallback), so the redispatch case needed a test, not a fix.
- `docs/design.md`: "Where `finish` pushes (AB-23)".
- Round 2 (d292d85), after review of attempt 01a25213:
  - Before the leased replace, `finish` pushes the commit the task branch is
    at to `<side branch>-replaced` by commit id; if that push fails, the head
    goes to the side branch and the task branch is not replaced. The warning
    names the backup branch.
  - `FinishFail::Release` carries `push_note`; the supervisor's failure path
    takes the branch from `code.branch` (the side branch after a side push)
    and keeps the note in the job's warnings.
  - `side_branch_name` strips trailing `-<job id>` suffixes, so a job that
    continues on a side branch does not nest its side branch's name.

## Decisions

- Replace the task branch only when it is still at the job's base commit, and
  lease on that commit. Nobody else's work is on the branch then, and the
  lease refuses the push if someone pushes between the check and the push.
- Otherwise push to the side branch, reusing the stop path's name, so a
  concurrent pusher's commit is never overwritten and the head is still
  pushed and recorded.
- Decide by ancestry against the remote's commit, not by parsing git's
  rejection text.
- Keep the replaced commit on a backup branch on every replace. Before this
  change a rewritten head was rejected and nothing on the remote was lost; a
  worker that runs `git reset --hard origin/main` or drops a commit would
  otherwise leave the last handoff commit on no remote branch. Every replace
  has a head that does not descend from the branch's commit, so there is no
  case where the backup can be skipped.
- Name the next side branch from the task branch, not from the side branch the
  job continued on, so chained side pushes stay under `MAX_JOB_BRANCH_LEN`
  (120 bytes, `shared_state.rs`), which would refuse a dispatch after about
  four nested names.

## Ruled out

- Carrying the previous code forward only: does not cover a worker that
  rewrites history. Reopen if replacing task branches causes a lost commit.
- Always pushing to a new branch on rejection: moves every rebased job off the
  task branch when nothing was at risk, and the next dispatch and the reviewer
  then follow the new branch. Reopen if the backup branches from replaces
  turn out to need as much manual cleanup as side branches would.
- Deciding from the push's error text: git's rejection messages vary by
  version and locale; the ancestry check against the commit `ls-remote`
  reports does not. Reopen only if `ls-remote` before every push proves too
  slow on a remote that matters.

## Verification

Round 1: `cargo test -p autobahn-client --test dispatch -- a_dispatch_after_a_failed_finish a_worker_that_rebases a_rewritten_head`:
3 passed. Mutations, each reverted: Replace changed to FastForward fails
`a_worker_that_rebases_its_branch_still_pushes_its_head`; Side changed to
FastForward fails `a_rewritten_head_goes_to_the_side_branch_when_the_task_branch_moved`;
the failure handoff's `code` set to none fails
`a_dispatch_after_a_failed_finish_starts_from_the_last_pushed_commit`.

Round 2: `cargo test -p autobahn-client --test dispatch --locked -- a_dispatch_after_a_failed_finish a_worker_that_rebases a_rewritten_head a_worker_that_resets a_failed_release_after a_failed_backup`:
6 passed, and the unit test `supervisor::tests::side_branch_names_do_not_nest`
passed. Mutations, each reverted:
- the backup push replaced by `Ok(())` fails
  `a_worker_that_resets_its_branch_leaves_the_old_tip_on_a_backup_branch` and
  `a_worker_that_rebases_its_branch_still_pushes_its_head`;
- dropping the push note from the failure path's warnings fails
  `a_failed_release_after_a_side_push_names_the_side_branch`;
- a failed backup push followed by the leased replace anyway fails
  `a_failed_backup_push_sends_the_head_to_the_side_branch` (the bare remote's
  `update` hook refuses `*-replaced`).

The review of attempt 01a25213 said no test catches `code: None` in the stop
path's handoff. Setting it to `None` (the `NewHandoff` in the stop path,
`supervisor.rs`) fails `the_next_job_after_a_stop_starts_from_the_jobs_base`
in `tests/supervisor.rs` (row 56) at its check of the stop handoff's commit,
and the unmutated test passes; so that case is covered.

## Left to do

- The lease refusing a push that lands between the `ls-remote` and the push is
  not tested; it would need a hook between `choose_push` and the push.
- The recovery handoff finding the head on the side branch is not tested.
- The fallback handoff body's branch name after a failed release following a
  side push is not asserted: with `release_response_lost` the release was
  applied, so the fallback handoff is refused and never recorded. The test
  checks the job's code and warnings instead.
- Side branches and `-replaced` branches are never deleted on the remote:
  `complete` deletes only `task/<ref>` there (and local `task/<ref>-*`
  branches), and `gc` deletes none. The lead deletes them by hand after
  reconciling a side branch with `task/<ref>`.
