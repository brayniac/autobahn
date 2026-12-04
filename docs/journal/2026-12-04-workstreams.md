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

Verification: `cargo test -p autobahn-server --test workstreams` and
`--test mcp` (`workstream_and_label_arguments_reach_the_service`) pass, as
do fmt, clippy and the full workspace test suite. The migration test does
not use a copy of a production database. It builds a fixture database
migrated to version 10 with `sqlx::migrate!(...).run_to(10, ...)`, inserts
a customer, project and two tasks with raw SQL, then opens it with the new
server and checks the tasks have no workstream and no labels. The other
tests cover each tool, the cross-project refusal by the service and by both
triggers, the search filters, the brief grouping and the error messages
after a project rename.

Mutations each seen to fail a test in the first round: keeping done
workstreams with no open tasks in the brief, inverting the label filter,
looking a slug up in any project, and (by the reviewer) removing both
triggers or the update trigger. Removing the insert trigger turned nothing
red until the second round added a raw `INSERT` to
`a_workstream_from_another_project_is_refused`. Second-round mutations,
each seen to fail a test: removing the insert trigger; dropping
`project_id` from the update trigger; dropping the update trigger's
`workstream not found` check; recording `workstream` or `labels` in
`task_updated` when unchanged; `normalize_slug` without lower-casing; the
typed key in `update_workstream`'s or `create_task`'s error; an empty
`open_tasks` in the brief.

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
- `project_brief` keeps `open_tasks` as it was (state then priority,
  project-wide) and adds `by_workstream` and `paused_workstreams`, whose
  groups hold task refs. The first round replaced `open_tasks` with groups
  of full tasks; review sent that back because agents read the flat list's
  project-wide state order and the task asked for grouping, not removal.
  Refs keep each task's fields in the response once.
- Active workstreams appear in the brief even with no open tasks, so an
  active goal with nothing queued is visible. Done workstreams appear only
  while they still have open tasks.
- No `autobahn-admin` subcommand for workstreams: they are managed through
  the MCP tools, which any customer member can call.
- Workstream slugs are trimmed and lower-cased before every lookup and on
  create, so `Launch` names `launch`; a string that is not a valid slug
  after that is refused, in `search_tasks` too.
- Error messages name the project's current key from the lookup, so a
  caller using a former key (an alias after a rename) sees the current one.
- The update trigger fires on `UPDATE OF workstream_id, project_id`, so
  moving a task between projects cannot leave it in the old project's
  workstream. Both triggers report a `workstream_id` naming no workstream
  as `workstream not found` before the cross-project check.
- `update_task` records `workstream` or `labels` in `task_updated` only
  when the value changed.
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
