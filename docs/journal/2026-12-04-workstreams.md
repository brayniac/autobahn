---
status: shipped
opened: 2026-12-04
updated: 2026-12-04
task: AB-119
branch: task/ab-119
prs: []
---
# Workstreams and task labels

## Goal

Let the owner and leads see and steer a project by goal: what each task
works towards, which goals are active or paused, and how much open work each
holds (AB-119, requested 2026-12-03). Before this change a task had project,
title, body, acceptance criteria, state, priority and assignee, and nothing
that grouped tasks (`crates/autobahn-server/migrations/` 0001-0010).

## What shipped

- `crates/autobahn-server/migrations/0011_workstreams.sql`: `workstreams`,
  nullable `tasks.workstream_id`, `task_labels`, and two triggers refusing a
  workstream from another project.
- `crates/autobahn-server/src/service/workstreams.rs`: create, update and
  list workstreams; label normalisation; the lookup that refuses a
  workstream from another project.
- `service/tasks.rs`: `workstream` and `labels` on create, update, the
  returned `Task` and the `search_tasks` filters.
- `service/projects.rs` `group_by_workstream`: the brief's `by_workstream`
  and `paused_workstreams`.
- `mcp.rs`: `create_workstream`, `update_workstream`, `list_workstreams`
  and the new arguments; `api.rs`: `GET /api/projects/{key}/workstreams`
  and `workstream`/`label` on `GET /api/tasks`.
- `service/attention.rs`: `catch_up` reports `workstream_created` and
  `workstream_updated`.
- docs/design.md "Workstreams and labels"; CHANGELOG under Unreleased with
  the upgrade note.

Verification: `cargo test -p autobahn-server --test workstreams` (6 tests:
migration 0011 on a database migrated to version 10 and populated with raw
SQL, each tool, cross-project refusal including the trigger, search filters,
brief grouping) and `--test mcp`
(`workstream_and_label_arguments_reach_the_service`). Three mutations were
each seen to fail their test: keeping done workstreams with no open tasks in
the brief, inverting the label filter, and looking a slug up in any project.

## Decisions (and why)

- Labels in a `task_labels` table, not a JSON column on `tasks`. The label
  filter is an `EXISTS` on the `(label, task_id)` index instead of a
  `json_each` scan of every task, and the primary key keeps a task's labels
  distinct. Tasks carry their labels in the response through a
  `json_group_array` subquery in `TASK_SELECT`.
- Labels are normalised (trimmed, lower-cased, deduplicated, sorted) and
  limited to 1-32 characters of a-z, 0-9, '-', '_' or '.', at most 10 per
  task, so `Bug` and `bug` are one label and the filter matches both.
- `update_task`'s `labels` replaces the whole set. Add/remove operations
  would need two more arguments for no case the task named.
- A workstream is addressed by project and slug; the slug is fixed after
  creation, so references in task history stay meaningful.
- Cross-project refusal: the slug is looked up in the task's project first.
  If it exists only in another project the caller can see, the error names
  that project (`Error::Invalid`); if it exists only in a customer the caller
  cannot see, the error is not found and names no project. The triggers in
  0011 enforce the same rule for writers that bypass the service.
- `project_brief` replaces `open_tasks` with the groups instead of returning
  both, to keep the brief from listing every task twice. This removes a
  field; the CHANGELOG says so under the upgrade note.
- Active workstreams appear in the brief even with no open tasks, so an
  active goal with nothing queued is visible. Done workstreams appear only
  while they still have open tasks.
- No admin CLI subcommand: any customer member can manage workstreams over
  MCP, and `autobahn-server`'s CLI covers only what has no MCP tool.
- Assigning a task to a paused or done workstream is allowed; the task did
  not ask for a rule, and a lead may file follow-up work against a goal
  before reopening it.

## Ruled out

- A JSON column for labels: see above. Reopen if labels gain structure
  (key/value) that a table row would not fit.
- Workstreams shared across projects: the task says a workstream belongs to
  one project. Reopen if a goal spanning projects comes up in practice.

## Left to do

- Assign existing AB tasks to workstreams after deploy (the lead; out of
  scope for AB-119).
- Deploy: server package upgrade on the autobahn VM with a backup first and
  the pin bump through a reviewed infra PR.
