---
status: shipped
opened: 2026-12-15
updated: 2026-12-15
task: AB-583
branch: task/ab-583
prs: [176]
commits: [e624ee41, 4304747f, e90292ef, 97427b20, 0ebcf517, e0e23540]
---

# Knowledge search: cover task handoffs and review findings

Continues [Knowledge search: OR matching, BM25 ranking and section indexing](2026-12-14-knowledge-search-bm25-sections.md) (AB-582, PR #169, `d9602adc`).

## Goal

Handoffs hold decisions, ruled-out options and open questions (`handoffs`); reviews hold confirmed defects (`reviews`, joined through `attempts`). `search_knowledge` covered `docs` only, so an agent needed a task reference to read them.

Extend `doc_sections_fts` and `search_knowledge` to index each task's latest non-group handoff (by markdown section, substituting a tied review's `corrected_handoff` when present) and each review's `findings` (excluding `claims` and attempt trajectories), backfill existing rows once at server start without repeating when there is nothing to index, add an optional `sources` filter (`doc`, `handoff`, `review`, default all), return at most one hit per doc and one per task, enforce customer visibility and `tasks.proposed = 0` at query time before `LIMIT`, keep refs and paths live across `project-rename` and `project-merge`, keep `search-eval` scoring docs only, and keep doc hits backward compatible for existing callers.

## What shipped

Landed across `e624ee41`, `4304747f`, `e90292ef`, `97427b20`, `0ebcf517` and `e0e23540`:

- **Migration `0023_knowledge_handoffs_reviews_fts.sql`** (`crates/autobahn-server/migrations/0023_knowledge_handoffs_reviews_fts.sql`):
  - Rebuilds `doc_sections_fts` with columns `(source UNINDEXED, source_id UNINDEXED, task_id UNINDEXED, position UNINDEXED, title, heading, body)` while copying any `doc` rows already indexed by migration 0020.
  - Adds `knowledge_backfill (source PRIMARY KEY, done_at)` and marks `'doc'` done when migrated doc rows exist.
  - Adds `knowledge_fts_rowids (source, item_key, fts_rowid) WITHOUT ROWID` and populates it for migrated doc rows so replacing a doc or a task's handoff deletes prior FTS rows by `rowid` instead of scanning UNINDEXED columns.
  - Adds `group_selections_handoff` index on `group_selections (handoff_id) WHERE handoff_id IS NOT NULL` for the selection tie-rule lookup.
- **Indexing and rowid tracking** (`crates/autobahn-server/src/service/docs.rs`, `service/handoffs.rs`, `service/training.rs`, `service/selections.rs`):
  - `insert_doc_sections`, `insert_handoff_sections`, and `delete_indexed_sections` keep `doc_sections_fts` and `knowledge_fts_rowids` in sync inside the caller's write transaction.
  - Handoffs are split with `split_sections` and indexed with empty FTS `title` (so a task title does not make unrelated handoff or review rows match). Only non-group handoffs (`group_id IS NULL`) are indexed; a newer non-group handoff replaces the task's prior indexed handoff sections.
  - Review `findings` (non-empty strings only, each split with `split_sections`) are appended under `source = 'review'`, `source_id = review_id`, `task_id = task_id`, with empty `title`. `claims` and trajectories are excluded.
  - Latest handoff selection in `index_review_in_tx` and `ensure_doc_sections_indexed` orders by `created_at DESC, id DESC`, matching `Service::latest_handoff` (`service/handoffs.rs`), `base_handoff` (`service/selections.rs`), and `attention` (`service/attention.rs`).
- **Startup backfill** (`Service::ensure_doc_sections_indexed` in `service/docs.rs`, called from `Service::open_with`):
  - Checks `doc`, `handoff`, and `review` independently in a read-only query (`BACKFILL_CHECK`), then re-checks inside one `BEGIN IMMEDIATE` transaction before filling any unindexed source and marking `knowledge_backfill`.
  - A database already populated by AB-582 keeps its doc rows and fills only handoffs and reviews. Sources whose existing rows emit zero FTS rows (such as reviews with whitespace-only `findings`) are marked in `knowledge_backfill` so subsequent starts take no write lock and do nothing.
- **Two-step query and `DocHit`** (`service/docs.rs`, `model.rs`, `mcp.rs`, `api.rs`, `search_eval.rs`):
  - `Service::search_knowledge_sources` keeps the two-step CTE query: `ranked` selects only `rowid`, `source`, `source_id`, `task_id`, `bm25(doc_sections_fts, 0.0, 0.0, 0.0, 0.0, 5.0, 2.0, 1.0)` and `position`, with `push_visible` on `COALESCE(d.customer_id, tp.customer_id)`, `t.proposed = 0`, optional `sources`, and project/customer scope inside `ranked`.
  - `deduped` partitions by `CASE WHEN source = 'doc' THEN 'd:' || source_id ELSE 't:' || task_id END` so each doc and each task contributes at most one hit; `chosen` joins base tables to derive live `customer`, `project`, `path`, `title`, `task` (`tp.key || '-' || t.number`), `task_state`, `author`, and `created_at` and applies `ORDER BY ... LIMIT`.
  - The outer query `CROSS JOIN`s `doc_sections_fts` with `ch.rowid = +doc_sections_fts.rowid` so SQLite scans the FTS matches once and reads `heading`, `body`, and `snippet()` (column 6 `body` preferred, falling back to `-1`) only for the chosen rows.
  - `DocHit` (`model.rs`) adds `source: KnowledgeSource` (`doc`, `handoff`, `review`), skips empty `path` in JSON for handoff/review hits, and skips `None` `task`, `task_state`, `author`, and `created_at` in JSON for doc hits.
  - MCP `search_knowledge` (`mcp.rs`) accepts optional `sources: Vec<KnowledgeSource>` (default empty = all). HTTP `GET /api/search` (`api.rs`) accepts optional comma-separated `sources=`. `web/` has no `/api/search` caller. `search-eval` (`search_eval.rs`) calls `search_knowledge_sources` with `&[KnowledgeSource::Doc]`.
- **Tests**: 19 integration tests and 1 ignored benchmark in `crates/autobahn-server/tests/knowledge_search.rs`, plus MCP/HTTP tests in `crates/autobahn-server/tests/mcp.rs` and doc-only scoring tests in `crates/autobahn-server/tests/search_eval.rs`.

## Attempt-to-handoff tie rule

When a review carries a `corrected_handoff`, its text replaces the original handoff body in `doc_sections_fts` only when the reviewed attempt `a` is tied to the task's latest non-group handoff `h` (`group_id IS NULL`, ordered by `created_at DESC, id DESC`):

1. **Direct id tie**: `a.handoff_id = h.id`.
2. **Job/session fallback**: `a.handoff_id IS NULL`, `a.job_id` and `h.session_id` are non-null and equal, `a.actor_id = h.actor_id` (same task), and the review is not older than `h`.
3. **Attempt-group selection tie**: a `group_selections` row has `handoff_id = h.id` and `chosen_attempt_id = a.id`.
4. **Selection of none**: a `group_selections` row has `handoff_id = h.id` and no chosen attempt. `h` is then a copy of the group's base handoff, and rules 1-3 are applied to the base handoff.
5. **Untied fallback**: if none of 1-4 holds, the attempt is not tied to `h` and `h.body` remains indexed.

`latest_corrected_handoff` (`service/docs.rs`) holds the rule. Three places call it:
- `select_attempt` (`service/selections.rs`): inserts the selection handoff, inserts the `group_selections` row (which references `handoffs(id)`), then queries `latest_corrected_handoff` and replaces the handoff's FTS sections if it returns a correction.
- `review_attempt` -> `index_review_in_tx` (`service/docs.rs`): when the review has a `corrected_handoff`, calls it for the task's latest non-group handoff and replaces its FTS sections if it returns a correction.
- `Service::ensure_doc_sections_indexed` -> `latest_corrected_handoff` (`service/docs.rs`): selects the newest non-null `corrected_handoff` (`ORDER BY r.created_at DESC, r.rowid DESC LIMIT 1`) matching the rule for each task's latest non-group handoff.

## Code paths and their effect on the index

| Category | Code path | Effect on `doc_sections_fts` / `knowledge_fts_rowids` |
| --- | --- | --- |
| Write handoff (checkpoint) | `Service::write_handoff` -> `insert_handoff` (`service/handoffs.rs`) | When `group_id IS NULL`, deletes prior handoff rowids for `task_id` via `knowledge_fts_rowids` and inserts sections of the new handoff in the same tx; marks `'handoff'` in `knowledge_backfill`. Group handoffs (`group_id IS NOT NULL`) are not indexed. |
| Write handoff (release) | `Service::release_task` / `release_task_job` -> `insert_handoff` (`service/tasks.rs`, `service/handoffs.rs`) | Same as above when a handoff is provided: replaces indexed handoff sections if `group_id IS NULL`, skips group handoffs. |
| Write handoff (selection) | `Service::select_attempt` -> `insert_handoff` (`service/selections.rs`) | Selection handoffs have `group_id IS NULL`, so `insert_handoff` replaces prior handoff sections. After `INSERT INTO group_selections`, if `latest_corrected_handoff` returns a correction of the copied handoff (the chosen attempt's, or the base handoff when `chosen` is `None`), replaces the selection handoff's indexed sections with that corrected text in the same tx. |
| Remove handoff | None (handoffs are append-only; no `DELETE FROM handoffs` in codebase) | N/A. |
| Write review | `Service::review_attempt` -> `index_review_in_tx` (`service/training.rs`, `service/docs.rs`) | Appends FTS rows for each non-empty string in `findings` (marks `'review'` in `knowledge_backfill` when rows are inserted). Leaves out `claims` and trajectories. If `corrected_handoff` is set and the attempt is tied to the task's latest non-group handoff under the tie rule, replaces that task's handoff rows in the same tx. |
| Remove review | None (reviews are append-only; no `DELETE FROM reviews` in codebase) | N/A. |
| Move task (rename project) | `Service::rename_project` (`service/projects.rs`) | No index change. `doc_sections_fts` stores `task_id` only; project key and task ref (`tp.key || '-' || t.number`) are derived at query time via joins. |
| Move task (merge project) | `Service::merge_project` (`service/merge.rs`) | No index change. Updates `tasks.project_id`, `tasks.number`, `docs.project_id`, and `docs.path`; query-time joins return the new project key, renumbered task refs, and moved doc paths, and old-key project scope resolves through `project_key_aliases`. |
| Delete task | None (tasks are never deleted; no `DELETE FROM tasks` in codebase) | N/A (`t.id IS NOT NULL` also guards the join in `ranked`). |
| Accept proposed task | `Service::accept_task` (`service/tasks.rs`) | No index change. Sets `tasks.proposed = 0`; query-time `t.proposed = 0` in `ranked` immediately exposes existing handoff and review rows. |
| Re-propose or decline task | `Service::update_task` (`service/tasks.rs`) | No index change. Held-actor text/label edits set `tasks.proposed = 1` (and declining keeps `proposed = 1`); query-time `t.proposed = 0` immediately hides its handoffs and reviews. |

## Benchmark (`write_handoff` FTS delete)

Synthetic corpus in `write_handoff_bench_2000_tasks` (`crates/autobahn-server/tests/knowledge_search.rs`): 2,000 tasks in one SQLite database on disk, each with a 10-section handoff indexed in `doc_sections_fts` (20,000 FTS rows total), 11 timed `write_handoff` calls on `WEB-1000` after 1 warmup.

Command:

```sh
cargo test --release --locked -p autobahn-server --test knowledge_search write_handoff_bench_2000_tasks -- --ignored --nocapture
```

- **Before `0ebcf517`** (`DELETE FROM doc_sections_fts WHERE source = 'handoff' AND task_id = ?`, full scan over UNINDEXED columns):
  - 11 runs: `6.13, 20.06, 23.88, 9.20, 10.18, 42.86, 13.68, 7.70, 8.95, 10.28, 9.56` ms
  - Median **10.18 ms** (min 6.13 ms, max 42.86 ms)
- **After `0ebcf517`** (`knowledge_fts_rowids` `WITHOUT ROWID` lookup + `DELETE FROM doc_sections_fts WHERE rowid = ?`):
  - Run set 1 (11 runs): `20.93, 2.51, 5.18, 1.68, 20.04, 46.46, 3.21, 3.67, 1.96, 1.30, 1.91` ms — median **3.21 ms** (min 1.30 ms, max 46.46 ms)
  - Run set 2 (11 runs): `3.13, 2.22, 1.80, 2.00, 6.82, 27.16, 5.43, 64.51, 1.98, 2.14, 2.68` ms — median **2.68 ms** (min 1.80 ms, max 64.51 ms)

The cause of the 20-65 ms outliers was not measured. The median dropped from about 10 ms to 2.7-3.2 ms at 20,000 FTS rows; other sizes were not measured. The same `knowledge_fts_rowids` path is used for `write_doc`.

## Mutation checks

Each filter was broken individually in `crates/autobahn-server/src/service/docs.rs`, confirmed red, and restored:

- Customer visibility (`push_visible` removed): failed `customer_isolation_and_proposed_task_visibility_before_limit` (`tests/knowledge_search.rs`, returned `acme` hit to `globex` actor).
- Proposed-task gate (`t.proposed = 0` removed): failed `customer_isolation_and_proposed_task_visibility_before_limit` (`tests/knowledge_search.rs`, returned `proposed_handoff_secret`).
- Project scope (`resolved_project` predicate removed): failed `project_and_customer_scopes_filter_handoffs_reviews_and_docs_and_sources_filter_works` (`tests/knowledge_search.rs`, returned 10 hits across all projects instead of 3 in `WEB`).
- Customer scope (`resolved_customer` predicate removed): failed `project_and_customer_scopes_filter_handoffs_reviews_and_docs_and_sources_filter_works` (`tests/knowledge_search.rs`, returned `globex/OPS` hits under `acme` scope).
- `sources` filter (`unique_sources` predicate disabled): failed `project_and_customer_scopes_filter_handoffs_reviews_and_docs_and_sources_filter_works` (`tests/knowledge_search.rs`, `sources = [Doc]` returned 10 hits instead of 4 docs).
- One-hit-per-task partition (`PARTITION BY` changed from `'t:' || task_id` to `'t:' || source || ':' || source_id`): failed `deduplicates_per_task_across_handoff_and_reviews_and_limit_keeps_best` (`tests/knowledge_search.rs`, returned 6 hits instead of 3, with 4 hits for `WEB-1`).
- Startup backfill re-check inside `write_tx()` (`ensure_doc_sections_indexed` second `BACKFILL_CHECK` removed): failed `two_processes_opening_unfilled_db_backfill_once` (`tests/service.rs`, 1,200 FTS rows instead of 600).

## Decisions

- **Single FTS table for all sources**: keeps BM25 scores comparable across docs, handoffs, and review findings and preserves the single-scan two-step query.
- **Empty FTS `title` for handoffs and reviews**: task titles are still returned in `DocHit.title` (via join to `tasks`), but leaving FTS `title` empty prevents a task's title from making unrelated review findings or handoff sections match with 5.0 title weight.
- **Separate `knowledge_backfill` markers per source**: an AB-582 database already has doc rows in `doc_sections_fts`, and a database whose reviews have only whitespace findings produces zero review FTS rows; per-source markers let startup backfill each source once and skip write locks on every subsequent start.
- **`knowledge_fts_rowids` `WITHOUT ROWID` table for replaceable items (`doc`, `handoff`)**: avoids O(N) full-table FTS scans on UNINDEXED columns inside write transactions while keeping review rows append-only with no extra rowid rows.
- **`DocHit` JSON representation**: `source` is always serialized; `path` uses `skip_serializing_if = "String::is_empty"` (omitted on handoff/review hits); `task`, `task_state`, `author`, and `created_at` use `skip_serializing_if = "Option::is_none"` (omitted on doc hits). Existing doc-hit callers see every field they previously read plus `source: "doc"`.

## Ruled out

- **Separate FTS tables for handoffs and reviews**: BM25 scores from tables with different document counts and term frequencies are not comparable, and a merged top-k query would need multiple scans and cross-table score calibration. Reopen if per-source tokenizers or ranking weights diverge enough that a unified FTS index cannot serve them.
- **Storing task refs or doc paths inside `doc_sections_fts`**: leaves stale refs or paths after `rename_project` or `project-merge` unless those operations reindex. Reopen only if query-time joins to `docs`/`tasks`/`projects` become a measured bottleneck.
- **Deleting old FTS rows by `WHERE source = ... AND task_id = ...` without a rowid index**: scanned all 20,000 FTS rows inside `write_handoff`'s write transaction (10.18 ms median at 2,000 tasks). Reopen if SQLite FTS5 gains secondary indexes on UNINDEXED columns.

## Review findings

- **`select_attempt` copied an uncorrected group handoff body into the index**: `select_attempt` creates a new non-group handoff whose body copies the chosen attempt's group handoff, while `attempts.handoff_id` still points at the group handoff. Fixed in `e90292ef` by extending the tie rule with `group_selections (handoff_id, chosen_attempt_id)` across `select_attempt`, `index_review_in_tx`, and `latest_corrected_handoff`, with three tests.
- **Latest-handoff tie-break mismatch**: `service/docs.rs` initially ordered handoffs by `created_at DESC, rowid DESC`, whereas `Service::latest_handoff`, `base_handoff`, and `attention` use `created_at DESC, id DESC`. Aligned to `created_at DESC, id DESC` in `e90292ef`.
- **Full-table FTS delete scan inside `write_handoff` and `write_doc`**: measured 10.18 ms median at 2,000 tasks; fixed in `0ebcf517` with `knowledge_fts_rowids` (2.68-3.21 ms median).
- **Selecting none brought a corrected claim back**: `base_handoff` copies the base handoff's original body, and no tie rule covered the copy. The startup fill had the same error. Rule 4 fixes both, and `index_review_in_tx` now calls `latest_corrected_handoff` instead of holding its own copy of the rule. Tests: `selecting_none_keeps_the_correction_of_the_base_handoff`, `startup_backfill_applies_every_correction_rule`.
- **The fill and incremental writes disagreed** when a newer handoff had the same session id and actor as one a review had corrected before. Rule 2 now requires that the review is not older than the handoff.
- **Rules without a test**: a late review of an older attempt, group handoffs in the review path and in the fill, the job tie and the actor check in the fill, and the newest of two corrections. Each now has one, and breaking each rule fails it.
- **Effect on doc ranking**, measured by the reviewer on a synthetic corpus (100 docs, 1,500 handoffs, 1,500 reviews; one run, loaded machine): a question made from a doc's goal sentence found the doc in the top 5 for 98 of 100 docs with docs only, and 92 of 100 with all sources. Median search time went from 3.6 ms to 74.7 ms. A caller that wants docs only passes `sources = ["doc"]` (97 of 100, 27.9 ms).

## Verification

Verified on 2026-12-15:

- `cargo fmt --all -- --check`: passed.
- `cargo clippy --locked --workspace --all-targets -- -D warnings`: passed (0 warnings).
- `cargo test --locked -p autobahn-server`: passed (472 passed, 0 failed, 5 ignored across all test targets, after merging main at `54a0adc6`, including 19 passed / 1 ignored in `tests/knowledge_search.rs`, 8 passed in `tests/mcp.rs`, 8 passed in `tests/search_eval.rs`, 19 passed in `tests/merge.rs`, and 55 passed / 1 ignored in `tests/service.rs`).

## Left to do

Nothing for AB-583.
