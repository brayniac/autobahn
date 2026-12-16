---
status: shipped
opened: 2026-12-15
updated: 2026-12-15
task: AB-1080
branch: task/ab-1080
prs: []
---

# Memory 1: memories schema and shared repository normalization

First of 13 tasks that build the shared memory designed in `docs/memory.md` (AB-585). Follows [Knowledge search: cover task handoffs and review findings](2026-12-15-knowledge-search-handoffs-reviews.md) (AB-583, `35bfa01d`). Scope is Section 10, item 1; no tool or service code writes memories yet (Memory 2).

## Goal

Land the storage the later tasks need, so they can be reviewed without schema changes: the `memories` tables and triggers, the measurement columns, one shared `repo_norm` normalization, and a larger `prompt_sources` limit.

## What changed

- `crates/autobahn-types/src/repo.rs`: `normalize_url` moved from `crates/autobahn-client/src/git.rs` (re-exported there, so callers are unchanged) and `normalize_project_repo` added. `projects.repos` holds host-less `owner/name`, which `normalize_url` leaves host-less.
- `crates/autobahn-server/migrations/0024_memories.sql`: `memories`, `memories_fts`, `memory_events`, `attempt_memories`, the nine triggers, `attempts.memory_arm`, `attempts.memory_fetch_status`, `tasks.lease_suppress_memories`. The SQL is the Section 1 block of `docs/memory.md` unchanged, with a header comment giving the rollback.
- `crates/autobahn-server/src/service/training.rs`: `MAX_PROMPT_SOURCES` 16 to 64.
- `crates/autobahn-server/src/service/merge.rs`: `project-merge` moves `memories.project_id` with the rest, in the merge transaction. Merge already refuses projects of different customers, so `memories_project_customer_update` accepts the move.
- `docs/memory.md`: Antigravity row updated for PR #175 (`scripts/connect-agent agy`, `.antigravity-plugin/`, `notices --hook antigravity`, `docs/agents.md`); the migration is named `0024_memories.sql` instead of `NNNN`.
- `docs/design.md` and `CHANGELOG.md`: the merge row, a schema section, the upgrade note and the 0024-only rollback.

## Decisions

- No `memories` count was added to the `project-merge` report. It would change `ProjectMerge`, the CLI output and the JSON for no reader yet. Reopen when a reader of the report needs it.
- The design's rollback was run as written and works as documented, including `ALTER TABLE ... DROP COLUMN` on the columns that carry a column-level CHECK.
- A self-supersession insert (`superseded_by = id`) is refused by `memories_superseded_by_insert` as `supersession cycle` before the `CHECK` runs. The design says both guard it; both do, and the test accepts the trigger's message.

## Verification

- `crates/autobahn-server/tests/memory_schema.rs`: a rejected row for each schema-enforced invariant in Section 1, with a positive control, and the rollback test (the previous migrations refuse before the steps, accept after, and a later start migrates again).
- Mutation check: removing each of the nine triggers from the migration in turn fails at least one test; removing the `memories` update from `merge.rs`, and setting the limit back to 16, fail `a_merge_moves_project_scoped_memories` and `prompt_sources_are_limited_to_64`.
- `cargo fmt --all -- --check`, `cargo clippy --locked --workspace --all-targets -- -D warnings`, `cargo test --locked -p autobahn-types -p autobahn-server`.

## Left to do

Memory 2 onward (`docs/memory.md` Section 10, items 2 to 13). Set this entry's state and `prs` when the pull request merges.
