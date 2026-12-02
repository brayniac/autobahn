---
status: shipped
opened: 2026-12-02
updated: 2026-12-02
task: AB-66
branch: task/ab-66
prs: []
---
# Rename a project's key, with former keys kept as aliases

Status: shipped. `autobahn-server project-rename OLD NEW [--force]` changes a
project's key; former keys keep resolving in every tool and endpoint.

## Goal

A project's key was fixed at creation. The owner wants to rename `AB` to
`AUTOBAHN` without breaking the refs that exist outside the database (task and
handoff bodies, docs, commit messages, branches `task/ab-N`, client job
records, config).

## What landed

- Migration `0008_project_key_aliases.sql`: `project_key_aliases (key PRIMARY
  KEY, project_id, created_at)`.
- `Service::rename_project` in `crates/autobahn-server/src/service/projects.rs`
  and the `project-rename` subcommand in `crates/autobahn-server/src/main.rs`.
  One transaction; validates NEW with `validate_key`; refuses a NEW that is
  another project's key or former key; refuses while a task holds a live lease
  (naming the refs) unless `--force`; records `project_renamed` with `{from,
  to, forced, leased}`. Renaming back to a former key deletes that alias row.
- `push_key_match` (same file) is used by `resolve_project` and
  `resolve_task` (`service/tasks.rs`), so every key and ref lookup accepts a
  former key. `create_project` refuses a former key.
- `/metrics` exclusion (`metrics.rs`, `NOT_EXCLUDED`) and the startup warning
  for unknown keys (`main.rs`, `sqlx_keys`) also match former keys.
- Client: dispatch takes the task's ref from the server's `get_task`
  (`crates/autobahn-client/src/dispatch.rs`), so the job record, prompt and a
  new task's branch name use the current key whichever key was typed.
- Docs: `docs/design.md` "Renaming a project"; README command table.

## Decisions

- CLI only, no MCP tool or HTTP route. The rename changes names that people
  and scripts outside the database use, and is rare; the operator commands
  `member-add` and `training-opt-in` are CLI-only too.
  Reopen if renames need to happen without shell access to the server host.
- `forced` in the event records whether `--force` was given, and `leased`
  lists the refs that held a live lease, so a forced rename with no leases is
  distinguishable from one that overrode leases.
- An expired lease (not yet swept) does not block the rename, matching how
  `claim_task` treats it.
- Pickup and dispatch needed no change to stay on the old branch: pickup
  checks out the handoff's `code.branch` (`lib.rs`, `checkout`), checkpoint
  pushes to that branch's upstream (`git.rs`, `push_target`), and dispatch
  sets `remote_branch` from `code.branch` (`dispatch.rs`,
  `prepare_and_spawn`). Tests `pickup_after_a_project_rename_continues_the_old_branch`
  (`tests/handoff.rs`) and `dispatch_after_a_project_rename_continues_the_old_branch`
  (`tests/dispatch.rs`) cover it; removing the `code.branch` assignment in
  dispatch makes the dispatch test fail with `task/site-1`.

## Ruled out

- Rewriting refs in task bodies, handoffs, docs or commit messages: those
  refs resolve through the alias, and rewriting history text loses what was
  written. Reopen if a reader needs old refs shown under the new key.
- Renaming remote branches: excluded by the task, and a handoff's
  `code.branch` already points at the old name. Reopen if a tool needs a
  task's branch name to match its current ref.
- Exposing rename over MCP restricted to admins: see Decisions.

## Verification

`cargo test --workspace --all-targets` (with the `GIT_CONFIG_*` variables
unset) passes, including the rename tests in
`crates/autobahn-server/tests/service.rs` (`rename_*`,
`renaming_back_to_a_former_key_leaves_no_self_alias`,
`a_former_key_stays_reserved_across_customers_and_case`), `tests/mcp.rs`
(`former_keys_resolve_over_mcp_and_the_api`), `tests/cli.rs`
(`project_rename_through_the_binary`) and `tests/training.rs`
(`metrics_exclude_projects`). Disabling the alias match in `push_key_match`
fails four of the five rename tests in `tests/service.rs`,
`former_keys_resolve_over_mcp_and_the_api` and
`dispatch_after_a_project_rename_continues_the_old_branch`; disabling it in
`NOT_EXCLUDED` fails `metrics_exclude_projects`.

## Left to do

- Rename the live `AB` project. An operational step after this is deployed;
  out of scope for AB-66.
- Migration numbers after this one, in the merge order set for these tasks:
  AB-50 (`0007_in_progress_from.sql` on `task/ab-50`) takes 0009 and AB-49
  takes 0010.
