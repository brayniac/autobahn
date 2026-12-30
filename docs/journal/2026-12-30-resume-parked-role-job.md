---
status: shipped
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

- `crates/autobahn-server/migrations/0034_handoff_role.sql`: `handoffs.role`.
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
  0034. No role job has run outside tests: this change comes first, and
  stage 1's deploy waits until the owner says so (answer to `AB-2258#q1`,
  2026-12-30).
- Only the latest handoff counts, so a later handoff that repeats the park
  lines, written without a job token by any actor that may claim the task,
  resumes it with no role, and a lead's own `dispatch` has only the role it
  names. A role job's worker can do neither. Found by the review of PR #333
  and left to AB-4670.

## Ruled out

- The parked job's `state.json`, found by the handoff's session id (the job
  id): the pass may run on another machine, and `gc` removes a parked job's
  directory after `job_dir_retention_days` (`DEFAULT_JOB_DIR_RETENTION_DAYS`
  is 14, `src/config.rs`), which an experiment can outlast. Reopen if the
  server stops recording handoffs per job.
- A park line naming the role in the handoff body: the worker writes the
  body, so it could name any role.

## Verification

All on 2026-12-30, Linux, one run each, on a machine with a load average
of 280 to 360 from other jobs.

- `tests/supervisor/roles.rs`:
  `a_parked_role_job_is_resumed_with_its_role_and_its_own_job_tokens`
  (the resumed job has role `integrator`, schema 4, the task's lease under
  its job id, two job tokens of its own whose `whoami` names it, and a worker
  MCP file with its worker token only) and
  `a_resume_whose_role_has_no_token_is_refused_and_starts_no_worker` (four
  refused passes, one note, no claim, no control directory, nothing minted;
  then a client with the token dispatches it with the role). Both pass.
- `experiment.rs` unit tests for the refusal and the no-role path, and
  `tests/dispatch.rs`
  `a_parked_experiment_is_resumed_when_its_experiment_finishes`, which now
  checks the no-role handoff and resumed job have no role.
- `memory_schema`'s rollback test runs the CHANGELOG's 0034 steps and
  passes.
- `cargo test --workspace --no-fail-fast`: 25 tests in 7 binaries failed,
  among them the rollback test (fixed). The other 24 are timing assertions.
  Re-run alone, 9 in `tests/dispatch.rs` passed. These failed again: 3 in
  `tests/supervisor.rs`, 1 in `sandbox_run.rs` and 3 in researcher's
  `write.rs`, a crate this change does not touch. A rerun of the other 8 is
  not on record. None of them reads handoffs, roles or the resume pass. They
  were not run on `main` for comparison. In the review of PR #333, on
  0815e1b, the 3 in `tests/supervisor.rs` and the one in `sandbox_run.rs`
  passed, and one in researcher's `write.rs` failed on its time limit.
- `.autobahn/pre-handoff` prints ok.
