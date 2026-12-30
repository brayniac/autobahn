---
status: open
opened: 2026-12-30
updated: 2026-12-30
task: AB-2258
branch: task/ab-2258
prs: []
commits: []
---
# A parked role job is resumed with its role

## Goal

A job dispatched with a factory role can park its task on SystemsLab
experiments. The client's resume pass (`[resume.projects]`) dispatched the
task again with no role, so the second run used the worker's own token, which
is not limited to the job. Found in AB-1284 and listed under "Limits" in
[2026-12-21-role-dispatch-client.md](2026-12-21-role-dispatch-client.md).
The rule is in `docs/design.md`, "Factory roles", "Resuming a parked role
job".

## What changed

- `crates/autobahn-server/migrations/0033_handoff_role.sql`: `handoffs.role`.
  `insert_handoff` (`src/service/handoffs.rs`) stores the actor's role when
  the handoff is written with a job token, and `list_handoffs` returns it
  (`autobahn_types::Handoff::role`, left out when none).
- `crates/autobahn-client/src/experiment.rs`: `Parked::role` from the latest
  handoff; `Backend::dispatch` takes the role; `Backend::role_refusal` and
  `Outcome::RoleRefused`.
- `crates/autobahn-client/src/dispatch.rs`: `Dispatcher::role_refusal`, the
  checks a role dispatch makes before anything is minted, shared with
  `dispatch_with` through `check_role`.

## Decisions

- The role is read from the server, stored per handoff when the handoff is
  written. Reading the actor's present role was the cheaper alternative (no
  migration), but `actor-role` may have changed it, and a role cleared to
  none would then resume the job with no role.
- A role that cannot be used is refused, never replaced by no role (the
  task's recommendation). The refusal counts no try, as an out-of-scope pass
  does (AB-3126): it is about this caller, and the service or another client
  may hold the role's token. Unlike out of scope, it gets a progress note
  (once per parked handoff), since no caller may ever have the token and the
  lead has to know, and `resume` exits 1.
- Only the checks that need no request are asked before the try. A refusal
  from the server (the mint, the `whoami` role) is a failed dispatch counted
  against `MAX_TRIES`, as any other.
- A handoff without `role` is read as no role, also from a server before
  0033. No server has run role jobs outside tests: stage 1's deploy waits for
  this change (owner's answer to `AB-2258#q1`, 2026-12-30).

## Ruled out

- The parked job's `state.json`, found by the handoff's session id (the job
  id): `gc` removes an uploaded job's directory after
  `DEFAULT_UPLOADED_RETENTION_DAYS` (1, `src/config.rs`), which an experiment
  can outlast, and the pass may run on another machine. Reopen if the server
  stops recording handoffs per job.
- A park line naming the role in the handoff body: the worker writes the
  body, so it could name any role.

## Verification

See "How to verify" in the branch's handoff; results are added below when
the run is done.
