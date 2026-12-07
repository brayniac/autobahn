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

## Decisions

- Replace the task branch only when it is still at the job's base commit, and
  lease on that commit. Nobody else's work is on the branch then, and the
  lease refuses the push if someone pushes between the check and the push.
- Otherwise push to the side branch, reusing the stop path's name, so a
  concurrent pusher's commit is never overwritten and the head is still
  pushed and recorded.
- Decide by ancestry against the remote's commit, not by parsing git's
  rejection text.

## Ruled out

- Carrying the previous code forward only: does not cover a worker that
  rewrites history. Reopen if replacing task branches causes a lost commit.
- Always pushing to a new branch on rejection: moves every rebased job off the
  task branch when nothing was at risk.

## Verification

`cargo test -p autobahn-client --test dispatch -- a_dispatch_after_a_failed_finish a_worker_that_rebases a_rewritten_head`:
3 passed. Mutations, each reverted: Replace changed to FastForward fails
`a_worker_that_rebases_its_branch_still_pushes_its_head`; Side changed to
FastForward fails `a_rewritten_head_goes_to_the_side_branch_when_the_task_branch_moved`;
the failure handoff's `code` set to none fails
`a_dispatch_after_a_failed_finish_starts_from_the_last_pushed_commit`.

Not tested: the lease refusing a push that lands between the `ls-remote` and
the push; the recovery handoff finding the head on the side branch.
