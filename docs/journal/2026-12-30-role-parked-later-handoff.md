---
status: shipped
opened: 2026-12-30
updated: 2026-12-31
task: AB-4670
branch: task/ab-4670
prs: []
commits: []
---
# A role-parked task is not resumed with no role after a later handoff

## Goal

AB-2258 ([2026-12-30-resume-parked-role-job.md](2026-12-30-resume-parked-role-job.md))
made the resume pass dispatch a parked task with the role stored on its
latest handoff. Its review (PR #333) found two paths that still started the
second run with no role, under the worker's own token, and said nothing:

1. a later handoff with no role that repeats the park lines, written by any
   actor that may claim the task (a lead, or a worker running with no role,
   also a held one, since `claim_task` checks `can_claim`, not trust);
2. a `dispatch` by hand with no role.

The rule is in `docs/design.md`, "Factory roles", "Resuming a parked role
job".

## What changed

- `crates/autobahn-types/src/experiment.rs`: `DROP_ROLE_LINE`
  (`autobahn-role: none`) and `has_drop_role_line`, read outside fences as
  park lines are (the fence walk is shared). `Handoff::drops_role`.
- `crates/autobahn-server/migrations/0035_handoff_drops_role.sql`:
  `handoffs.drops_role`. `insert_handoff` (`src/service/handoffs.rs`) sets it
  when the body has the line and `may_drop_role` holds: not held,
  `can_accept`, no job token.
- `crates/autobahn-client/src/experiment.rs`: `parked_role` reads a task's
  handoffs newest first (up to `ROLE_LOOKBACK`, 100) and names the newest
  role job's parked handoff, stopping at a drop. `Live::parked` reads 100
  handoffs instead of 1 and sets `Parked::missing_role` when the latest has
  no role. `Outcome::RoleMissing`, refused before a try is counted, with one
  note per latest handoff naming both. `dry_run`, which `resume --dry-run`
  now calls, adds the role refusal after each task's states.
- `crates/autobahn-client/src/dispatch.rs`: `refuse_without_parked_role`, in
  `dispatch_job` after `get_task` and before the claim, for every dispatch
  with no role.
- `crates/autobahn-client/src/groups.rs`: `dispatch_group` makes the same
  check before `create_group`, so a refused group dispatch leaves no open
  group.
- `crates/autobahn-server/src/service/selections.rs`: `select_attempt`
  writes its handoff with `handoffs::Body::Server`, which never sets
  `drops_role`. The handoff is composed from the chosen attempt's handoff
  (or the group's base handoff) and written as the lead, so a held worker's
  drop line would otherwise have been stored as the lead's own drop.
  `write_handoff` and `release_task` pass `Body::Actor`; they are the only
  other callers of `insert_handoff`.
- `plugins/autobahn-skills/skills/experiment/SKILL.md`: the hand dispatch
  names `role` and the drop line, and says to keep the park lines in the
  handoff that drops the role; autobahn-skills 0.4.30. `role_note` says the
  same, and AB-188's `handoff_fix` says to leave out a drop line you do not
  mean when copying the latest handoff's body.

## Decisions

- The ids are not compared. The look back takes any earlier handoff that
  parks and has a role, so a later handoff that adds an id, leaves one out,
  parks on other ids, or a handoff in between with no park lines, does not
  end the role. Comparing ids was the task's first reading, and each change
  of the list would have been a way around it.
- A role job's handoff that does not park does not name a role: only a
  parked task is resumed, and a task that a role job once worked but never
  parked keeps dispatching as before. Once a role job has parked the task,
  though, the look goes past later handoffs that do not park, so the role
  lasts until a drop, also after the resumed job has finished with no park
  lines. Kept: it fails safe, and the refusal names the way out. Reopen if
  finished role-parked tasks are refused often in practice.
- The drop is a line in a handoff, stored by the server as `drops_role` only
  for a trusted actor that may accept tasks, writing with no job token. The
  client cannot tell an author's trust; the server can, when the handoff is
  written. `can_accept` keeps out worker actors (a trusted worker running
  with no role, too), which `is_held` alone would not. The line from anyone
  else is stored as text, not refused: a role job's supervisor writes the
  worker's handoff file, and refusing it would lose the handoff.
- `dispatch` refuses rather than warns: the warning would be on a job whose
  worker already has the worker's own token, which is what the rule
  prevents, and the session that dispatches may be a worker's.
- A full window of 100 handoffs with neither a role job's park nor a drop is
  refused in the pass, and in `dispatch` for a task labelled `experiment`;
  any other task is dispatched, so a long-lived task with no role is not
  stopped. Reopen when `list_handoffs` takes a cursor.

## Ruled out

- A task label to drop the role: the client cannot see who set it.
- Reading the author's trust at resume time (a join on `actors`, no
  migration): `actor-intake` can change it after the handoff was written, as
  `actor-role` can change a role (the reason 0034 stores `role`).
- Comparing the experiment ids of the earlier and later handoffs: see
  Decisions.

## Verification

On 2026-12-31 a T2 review of the branch at fddde58 found that a handoff the
server composes for a selection could store a worker's drop line (fixed
here). It confirmed the migration and its rollback SQL (run on a scratch
database), and rack-ci/test passed on that head; the client failures seen earlier under load (load
average 130 to 470) were timeouts in tests this change does not touch.

Each new test was checked against a mutation, each alone:

- `parked_role` returns `None` at once: fails the three
  `..._later_handoff_...` tests in `tests/supervisor/roles.rs`,
  `a_dispatch_with_no_role_of_a_role_parked_task_is_refused` and the unit
  test `parked_role_looks_past_later_handoffs_to_a_drop`.
- No `refuse_without_parked_role` call in `dispatch_job`: fails
  `a_dispatch_with_no_role_of_a_role_parked_task_is_refused`.
- `dry_run` without `role_outcome`: fails
  `a_dry_run_says_a_role_would_be_refused`.
- `actor.role` bound without the job check: fails
  `a_handoff_without_a_job_token_stores_no_role` (server `tests/roles.rs`).
- `may_drop_role` without `!is_held()`, or without `can_accept`: fails
  `only_a_trusted_actor_that_may_accept_drops_a_role`.
- The drop line read inside fences: fails that test and
  `the_drop_role_line_is_a_line_of_its_own_outside_a_fence`.
- Ids compared: fails `a_later_handoff_on_other_ids_does_not_drop_a_parked_role`
  and the `parked_role` unit test.
- `select_attempt` passing `Body::Actor`: fails
  `a_selection_handoff_never_drops_a_role` (server `tests/groups.rs`).
- `Live::parked` taking `ParkedRole::Unknown` as no role, or `dispatch`
  letting an `experiment` task with a full window through: each fails
  `a_full_window_of_handoffs_without_a_role_is_refused`.
- No check in `dispatch_group` before `create_group`: fails
  `a_group_dispatch_of_a_role_parked_task_makes_no_group`.
- `may_drop_role` without the job check: no test fails; the check is
  redundant today, because every role that runs jobs is held.
