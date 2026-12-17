---
status: shipped
opened: 2026-12-17
updated: 2026-12-17
task: AB-591
branch: task/ab-591
prs: []
---
# Chained project merges: old keys' slugs, and the report

Status: shipped. Follow-up to [AB-586](2026-12-14-project-merge.md), whose
second review found that a key merged into the source of a merge stopped
naming its workstream once the source was merged again.

## Goal

Merge OLD into NEW, then NEW into TOP: `create_task project=OLD
workstream=viaold` filed the task in TOP's `viaold` instead of the one that
came from OLD. `workstream_slug_aliases` was missing from the `project-merge`
report, which the README says lists the rows changed per table.

## What landed

- `Service::merge_project` (`crates/autobahn-server/src/service/merge.rs`)
  writes a `workstream_slug_aliases` row for every key the source's projects
  had: its own key, its `merged = 0` rename aliases, and now the keys merged
  into it earlier (`merged = 1` in `project_key_aliases`). A row a key already
  has for a slug is left alone (`INSERT OR IGNORE`): it already names that
  key's original workstream (which this merge moves by id), whereas the
  source's own workstream of that slug may be a different one after an earlier
  collision.
- `ProjectMerge.workstream_slug_aliases` (`crates/autobahn-server/src/model.rs`)
  counts the rows written; `project-merge` prints it and the `project_merged`
  event carries it.
- `crates/autobahn-server/tests/merge.rs`
  `a_chained_merge_keeps_a_merged_into_source_keys_slugs`: red before the fix
  (`left: Some("viaold"), right: Some("new-viaold")`), and it also pins the
  doc paths and the ref of OLD's own task through two merges.
- `crates/autobahn-server/tests/cli.rs` `project_merge_through_the_binary`
  checks `  workstream_slug_aliases: 2` in the dry run's and the real output.
- `docs/design.md`, "Merging a project into another": the table rows and the
  docs, workstreams and event bullets.

## Decisions

- The docs need no change: a path OLD had keeps its own doc through a chain,
  because the merge stacks the prefixes on the alias (`project_key_aliases
  .doc_prefix`, `merge.rs`). What the reviewer saw, `OLD/plan` reading NEW's
  and then TOP's `plan`, is the documented fallback for a path OLD never had
  (`read_doc` falls back to the path as given, `service/docs.rs`); after a
  chained merge the project OLD names is TOP, so it reads TOP's. Documented in
  `docs/design.md` rather than changed, because removing the fallback would
  make `OLD/<path>` a 404 where `list_docs OLD` lists the path, and because
  the same rule already applies after one merge.
- `task_ref_aliases` is left as it was. A ref names a number the project
  reached; a key merged into the source never had the source's later numbers,
  and inserting rows for it would collide on the `(key, number)` primary key
  with the rows its own merge wrote. Refs in the chained case already resolve
  to the right task, which the test checks.
- The changelog gets a new entry under Unreleased: AB-586 shipped in 0.1.27,
  which is tagged.

## Ruled out

- Stacking the slug names as well (`<old>-<slug>` per merge, so `OLD/viaold`
  would be a distinct slug). The alias table already maps key to workstream id;
  a second rename would need every caller to know the depth. Reopen if a
  reader wants the slug text itself to say which merge a workstream came from.

## Left to do

- Nothing for this fix. A very long chain of merges can push a stacked
  `doc_prefix` past the 200-character doc path limit; the merge is then
  refused with the paths listed, and `--doc-prefix` gets past it.

## How to verify

`cargo test -p autobahn-server` (21 tests in `tests/merge.rs`), `cargo fmt
--all --check`, `cargo clippy -p autobahn-server --all-targets -- -D warnings`.
