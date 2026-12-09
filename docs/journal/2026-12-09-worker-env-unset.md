---
status: shipped
opened: 2026-12-09
updated: 2026-12-09
task: AB-154
branch: task/ab-154
prs: []
---
# Refuse a timer dispatch when a worker's `env` variable is unset

## Goal

`autobahn-client resume AB --worker claude-opus`, run from a shell without
`CLAUDE_CONFIG_DIR`, dispatched AB-152 as job 6b197c49-9587-0 on
2026-12-09. The worker config lists `env = ["CLAUDE_CONFIG_DIR"]`.
`Dispatcher::worker_env` (crates/autobahn-client/src/dispatch.rs) copies only
the listed names present in the client's environment, so Claude Code started
in its default profile, where the `autobahn` MCP server failed with HTTP 401
(`AUTH_HEADER_REJECTED`, the trajectory's init line shows it `failed`). The
worker could not call `write_doc`. It wrote the doc to a file in the job
directory, which the job's end cleanup deleted; the lead recovered the text
from the trajectory (from the task body; the trajectory is not in the tree).

The goal is that `resume` and `maintain` do not start a worker without a
variable its `env` lists, and that an experiment worker without write_doc
keeps the doc text somewhere that survives the job.

## What shipped

- `Dispatcher::missing_env` returns the names in a worker's `env` absent
  from the client's environment. `dispatch_with` computes it right after
  `check_dispatch`. With `JobOptions::require_env` it bails before the
  task's `get_task`, lock and claim, naming the worker and the variables and
  how to fix it. Without it the same message is appended to the job's
  warnings (via `prepared.warnings`, so it is in the spec, the state and the
  returned `Job`).
- `resume` (`experiment.rs`, `ClientBackend::dispatch`) and `maintain`
  (`maintain/mod.rs`) pass `require_env: true`. The MCP `dispatch` tool
  (`mcp.rs`) uses `JobOptions::default()`, so it warns.
- `TPL_EXPERIMENT` tells a worker whose autobahn MCP tools are unavailable
  to put the doc's full text in the handoff file, because files it writes
  outside the worktree are deleted at the job's end. The
  `autobahn-experiment` template version changes with it.
- README "Maintainer sweeps" and "Experiment tasks" say the worker's `env`
  variables must be in the timer's environment, and both unit examples show
  one. docs/design.md records the rule next to the existing
  `CLAUDE_CONFIG_DIR` paragraph.

## Decisions

- Refuse for `resume` and `maintain`, warn for the MCP `dispatch` tool. The
  task preferred refusing everywhere unless a documented use breaks.
  docs/agents.md documents a profile "started without CLAUDE_CONFIG_DIR"
  (`laptop-main`), and docs/design.md says a worker reads `~/.claude.json`
  when the dispatching session lacks the variable. A session in that profile
  has the variable unset by design, and a worker started without it runs in
  the same profile, which is correct. Refusing in the MCP tool would break
  dispatch from that profile with a shared client.toml. A timer has no
  session profile, so an unset variable there is a configuration gap.
- A variable set to the empty string counts as present. The check is about
  the name reaching the worker, which `worker_env` does for an empty value.

## Ruled out

- Refusing in the MCP `dispatch` tool too: breaks the default-profile use
  above. Reopen if client.toml gains per-profile worker config, or a
  default-profile session is shown never to dispatch such a worker.
- A `--allow-missing-env` flag on `resume`/`maintain`: no documented use
  needs it; removing the name from the worker's `env` has the same effect.
  Reopen if a default-profile timer setup with a shared client.toml appears.

## Verification

`a_missing_env_variable_is_refused_or_warned` in
crates/autobahn-client/tests/dispatch.rs: with `require_env` the dispatch
fails naming the worker and only the missing variable, the task stays
`ready` with no lease and no `task/web-1` branch; without it the job
succeeds with the warning. Mutations: making the refusal `if false && ...`
fails the test at the `unwrap_err`; dropping the warning extend fails it at
the warnings assert. `cargo test -p autobahn-client` and
`cargo clippy --all-targets -- -D warnings`: see the handoff of this task
for the run's result.

## Left to do

Nothing for this task. The client must be reinstalled on each machine for
the change to apply to `resume` and `maintain` timers.
