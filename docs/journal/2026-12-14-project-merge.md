---
status: shipped
opened: 2026-12-14
updated: 2026-12-14
task: AB-586
branch: task/ab-586
prs: []
---
# Merge one project into another

Status: shipped. `autobahn-server project-merge SOURCE DEST` moves a project's
tasks, docs, workstreams, events and usage into another project, and old task
refs keep resolving. It has not been run on the production database.

## Goal

Archive a project whose work has moved into another one, with its cost and
usage counted in the destination. `project-rename` (see
[that entry](2026-12-02-project-rename.md)) cannot do it, because the two
projects' task numbers collide. Refs are stored outside the database, so every
`OLD-N` has to keep resolving.

## What landed

- Design: `docs/design.md`, "Merging a project into another".
- Migration `0020_project_merge.sql`: table `task_ref_aliases`; columns
  `project_key_aliases.merged` and `.doc_prefix`, `projects.merged_into` and
  `tasks.training_withheld`.
- `Service::merge_project` in `crates/autobahn-server/src/service/merge.rs`,
  and the `project-merge` subcommand in `main.rs`.
- `resolve_task` (`service/tasks.rs`) looks up a ref under a merged key only
  in `task_ref_aliases`. `read_doc` and `write_doc` (`service/docs.rs`) map a
  path given with a merged key to the moved doc. `refuse_merged`
  (`service/projects.rs`) refuses project writes to the emptied project.
- `autobahn-client`'s dispatch resolves the ref of an unfinished job whose key
  differs from the task's; it compared numbers before, and a merge changes
  those.

## Decisions

- One alias row per task, not an offset per key. An offset needs gap-free
  numbers and an upper bound per key, and every stored offset is recomputed
  when the destination is itself merged. Rows name the task id.
- The source's row stays under the key `OLD_MERGED`. `OLD` has to name the
  destination, and the overview and usage page read every listed project by
  key, so a row still keyed `OLD` would count the destination twice.
- The source's own project events (`project_created`, `training_changed` and
  three others) stay on its row; all others move.
- `training_withheld` is on the task, set when the source is opted out at the
  merge. A mark on existing attempts, the first design, missed a job that
  uploads its attempt after the merge and a later prompt that carries the
  task's body.
- A doc path that is taken refuses the merge, rather than being renamed. The
  operator picks another `--doc-prefix`.
- No `--force` for live leases, no merge across customers, and no merge while
  an attempt group in the source can still run jobs (its prompt names the ref).

## Review findings

A fresh reviewer read the design before any code (first version 90290a9). It
raised eight points; the revised design answers each. Changed: the training
mark (above); writes by requests in flight during the merge, checked again
inside the write transaction; doc paths under the old key, which would have
overwritten the destination's doc of that path; finished attempt groups that
can reopen. Documented only: the source's `repo`, the client's
`[resume.projects]` and `maintain` entries, exclusion lists, and upgrading the
server before a dry run.

## Ruled out

- SQL triggers that refuse rows in a merged project, in place of the check in
  the service: they reach the caller as a database error (500), and do not
  cover `update_project`. Reopen if something other than the service writes to
  the database.
- Keeping each moved row's original project, so that lead windows attribute as
  before: only the attributed/unattributed split can change, not a total.
  Reopen if that split is used for a decision on a merged project.
- Merging the two `repos` lists: it changes what `maintain` sweeps. Set them
  with `update_project`.

## Verification

`cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D
warnings` and `cargo test --workspace` with the `GIT_CONFIG_*` variables unset.
The tests are `crates/autobahn-server/tests/merge.rs`,
`merged_refs_resolve_over_mcp_and_the_api` (`tests/mcp.rs`),
`project_merge_through_the_binary` (`tests/cli.rs`),
`an_exclusion_hides_projects_merged_into_a_hidden_one` (`tests/web.rs`) and
`a_job_under_a_merged_key_is_found_by_the_task_scan`
(`crates/autobahn-client/tests/supervisor.rs`). 28 mutations of the server
(each refusal, the ref lookup, numbering, each moved table, the training mark,
the dry-run rollback and others) each failed at least one of them, and
comparing numbers again in the client failed the last one.

On a Mac at a load average near 190, fmt and clippy passed and the workspace
tests had 14 failures, all in `autobahn-client`. 13 in `tests/dispatch.rs`
timed out waiting for a job and passed when run again. The other,
`recovery_stops_an_idle_worker`, has a 10 s wall-clock limit: it also failed 3
of 4 runs with the base commit's `dispatch.rs`, and with a longer wait its job
finished. A full run at normal load has not been done.

Not tested: `record_attempt` and `review_attempt` reading the task again under
the write lock, which matters only when a merge commits between the two reads.

## Left to do

- Run the merge on production: upgrade the server, remove the source's client
  and exclusion-list entries, back up, `--dry-run`, then merge.
