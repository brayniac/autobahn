---
status: open
opened: 2026-12-30
updated: 2026-12-30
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
- `plugins/autobahn-skills/skills/experiment/SKILL.md`: the hand dispatch
  names `role` and the drop line; autobahn-skills 0.4.29.

## Decisions

- The ids are not compared. The look back takes any earlier handoff that
  parks and has a role, so a later handoff that adds an id, leaves one out,
  parks on other ids, or a handoff in between with no park lines, does not
  end the role. Comparing ids was the task's first reading, and each change
  of the list would have been a way around it.
- A role job's handoff that does not park does not name a role: only a
  parked task is resumed, and a task that a role job once worked but never
  parked keeps dispatching as before.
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

Outcome open. On 2026-12-31, at a load average of 130 to 470 on the build
machine, `cargo test --locked -p autobahn-client` passed the new unit tests
in `src/experiment.rs` once the fake backend kept each note's text (commit
665f6524). The failures in `tests/dispatch.rs` (idle stop, `extend_job`,
`gc`, supervisor handoffs), `tests/notices.rs` (broken pipe) and
`tests/sandbox.rs` were timeouts and host faults in tests this change does
not touch, and they have not been run again on an idle machine.
`-p autobahn-server` passed every binary up to `tests/cli.rs`, where
`roles_are_set_at_token_create_and_by_actor_role` failed on a token create,
which this change does not touch. The binaries after it, `tests/roles.rs`
among them, and the mutations have not been run yet.
