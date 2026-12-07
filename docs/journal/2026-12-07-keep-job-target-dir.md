---
status: shipped
opened: 2026-12-07
updated: 2026-12-07
task: AB-130
branch: task/ab-130
prs: []
---
# Worker prompt: keep the job's CARGO_TARGET_DIR

## Goal

Dispatch sets `CARGO_TARGET_DIR=<job dir>/target` (AB-120). A repository's own
agent instructions can tell a worker to point it at the main checkout, so jobs
on different commits share one build directory. Per the AB-130 task body, two
gate runs in a main checkout failed with a compile error in untouched code,
consistent with a dependency linked from an older base. Which build wrote the
stale artifact was inferred, not shown.

## What shipped

- `crates/autobahn-client/src/dispatch.rs`: a paragraph at the end of
  `TPL_TAIL` telling the worker to keep `CARGO_TARGET_DIR`; test
  `prompt_tells_the_worker_to_keep_cargo_target_dir`; the pinned template
  version in `template_version_is_pinned` updated.
- `README.md` (job directories paragraph) and `docs/agents.md` ("Preparing a
  repository for dispatch"): repositories should exempt dispatched workers via
  `AUTOBAHN_WORKER`.

## Decisions

- Item 3 (note in the job result when the job's `target/` stayed empty although
  cargo ran) is declined. The supervisor does see the worker's process group
  and its members' environments (`kill_worker_group` in `procs.rs`, the
  `child_outside_group` poll in `progress.rs`) and, for Claude and pi workers,
  the tool calls in the trajectory. A poll of the process table misses a cargo
  run shorter than the poll interval, and reading cargo invocations from the
  trajectory needs one parser per `trajectory_format`. An empty `target/` is
  also the normal result of a task that runs no build. Reopen if a
  stale-artifact failure recurs in a dispatched job, or if the supervisor gains
  a per-format trajectory parser for another reason.

## Ruled out

- Enforcing the value by wrapping the worker's shell: the client does not
  control variables exported inside a worker's shell (AB-130 task body).
