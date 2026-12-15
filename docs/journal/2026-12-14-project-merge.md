---
status: shipped
opened: 2026-12-14
updated: 2026-12-15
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
- Migration `0021_project_merge.sql`: tables `task_ref_aliases` and
  `workstream_slug_aliases`; columns `project_key_aliases.merged` and
  `.doc_prefix`, `projects.merged_into` and `tasks.training_withheld`.
- `Service::merge_project` in `crates/autobahn-server/src/service/merge.rs`,
  and the `project-merge` subcommand in `main.rs`.
- `resolve_task` (`service/tasks.rs`) looks up a ref under a merged key only
  in `task_ref_aliases`. `read_doc`, `write_doc` (`service/docs.rs`) and the
  web doc pages (`web/mod.rs` `doc_data`) map a path given with a merged key
  to the moved doc. `workstream_alias` (`service/workstreams.rs`) and
  `Service::resolve_workstream_slug` resolve a workstream slug given with a
  merged key (or old task ref in `update_task`) through
  `workstream_slug_aliases` first, falling back to the destination's slugs, in
  `create_task`, `update_task`, `update_workstream`, `search_tasks`,
  `search_tasks_page`, `workstream_state_counts` and the web board's `?ws=`
  filter. `refuse_merged` (`service/projects.rs`) follows `merged_into` to the
  final destination and refuses project writes to any emptied project.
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
- Workstream slugs under a merged key resolve through a `workstream_slug_aliases`
  table (`(key, slug) -> workstream_id`), populated for every moved workstream
  and each key the source had at the merge, including unrenamed slugs so a
  second merge can rename them without breaking lookups. `update_task` uses the
  key from its task ref the same way, so `OLD-1` with `workstream=core` selects
  OLD's `core` while `NEW-5` selects NEW's `core`.

## Review findings

A fresh reviewer read the design before any code (first version 90290a9). It
raised eight points; the revised design answers each. Changed: the training
mark (above); writes by requests in flight during the merge, checked again
inside the write transaction; doc paths under the old key, which would have
overwritten the destination's doc of that path; finished attempt groups that
can reopen. Documented only: the source's `repo`, the client's
`[resume.projects]` and `maintain` entries, exclusion lists, and upgrading the
server before a dry run.

An implementation review of 55643f0 on 2026-12-15 had seven findings. Five are
fixed on this branch:
- `web/mod.rs` (`doc_data`) passed the resolved `p.key` to `read_doc`, bypassing
  a merged key's `doc_prefix` on `/d/OLD/...` and `/d.json/OLD/...`; fixed by
  passing the typed key.
- Colliding workstream slugs under a merged key acted on the destination's
  workstream; fixed with `workstream_slug_aliases` in migration 0021 and lookups
  in `create_task`, `update_task`, `update_workstream`, `search_tasks`,
  `search_tasks_page`, `workstream_state_counts` and the web board's `?ws=`.
- `refuse_merged` (`service/projects.rs`) followed only one `merged_into` hop
  and named `NEW_MERGED` after `OLD` -> `NEW` -> `TOP`; fixed with a recursive
  query to the final destination.
- `CHANGELOG.md` and `docs/design.md` contradicted each other about older
  servers on the migrated database; all three places now state that an older
  server refuses to start because sqlx reports the unknown migration, and refs
  can resolve to the wrong task only if an older `serve` process is still
  running during the merge.
- `--help` (`main.rs`) and `README.md` said `--dry-run` writes nothing; both
  now state that it applies pending migrations and changes nothing else.

The other two needed no change here: `task/ab-537` also adds a migration, so
it takes the next free number when it merges, and the research tool compares
returned refs with the ones it stored, which differ after a merge.

## Ruled out

- Resolving colliding workstream slugs by a naming rule (trying `<old>-<slug>`
  first) instead of `workstream_slug_aliases`: a slug renamed again in a second
  merge would resolve wrongly, whereas a row pointing to `workstreams.id` stays
  valid across later merges. Reopen only if chained merges are prohibited.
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

On 2026-12-15, after the review fixes, added
`web_doc_pages_under_a_merged_key_read_the_moved_doc` and
`web_board_workstream_filter_under_a_merged_key_selects_the_moved_workstream`
(`tests/web.rs`) and five tests in `tests/merge.rs`
(`refusal_after_a_second_merge_names_the_final_project`,
`create_task_and_update_task_resolve_colliding_workstreams_under_old_keys`,
`update_workstream_resolves_colliding_slug_under_old_key`,
`search_tasks_and_counts_resolve_colliding_workstream_under_old_key`,
`workstream_aliases_survive_a_second_merge_that_renames_again`). Nine
mutations covering the fixes (passing `p.key` in `doc_data`, skipping
`resolve_workstream_slug` on `/p/KEY?ws=`, skipping `workstream_alias` in
`workstream_for_task`, `update_workstream`, `task_query` and
`workstream_state_counts`, passing `before.project` instead of the ref key in
`update_task`, omitting unrenamed workstreams from `workstream_slug_aliases`,
and single-hop `refuse_merged`) each failed its test(s). With `GIT_CONFIG_*`
unset: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets
-- -D warnings`, `cargo test -p autobahn-server` (all suites green; 18 in
`merge`, 74 in `web` + 1 ignored screenshot helper) and
`cargo test -p autobahn-client --test supervisor merged_key` (1 passed) all
passed. `origin/main` still stops at migration `0019_files_flags.sql`, so
the migration was still 0020. It became `0021_project_merge.sql` when #169
(`0020_doc_sections_fts.sql`) merged first.

Not tested: `record_attempt` and `review_attempt` reading the task again under
the write lock, which matters only when a merge commits between the two reads.

## Left to do

- Run the merge on production: upgrade the server, remove the source's client
  and exclusion-list entries, back up, `--dry-run`, then merge.
