---
status: shipped
opened: 2026-12-15
updated: 2026-12-15
task: AB-1081
branch: task/ab-1081
prs: []
---

# Memory 2: write, review and read memories in the service

Second of the 13 tasks of `docs/memory.md` Section 10 (AB-585). Follows [Memory 1](2026-12-15-memories-schema.md) (AB-1080, `baae4299`), which added the tables.

## Goal

Implement the rules on who may write, activate, replace, retract and see a memory, before any tool exposes them. Two owner decisions had to hold: only a human actor activates, retracts or supersedes an owner rule or a `user`-scoped memory, and a customer's memory never reaches someone outside that customer, in a result, an error or a conflict report.

## What changed

- `crates/autobahn-server/src/service/memories.rs`: `write_memory`, `review_memory` (`accept`, `retract`), `get_memory`.
- `crates/autobahn-server/src/service/memory_lint.rs`: size, character and secret checks, instruction-override phrases, and matching of customer identifiers, with no database access.
- `crates/autobahn-types/src/memory.rs`: the scope, type, authority and source-kind enums.
- `service/projects.rs`, `service/tasks.rs`: `find_customer`, `find_project` and `find_task` take a connection; `resolve_customer`, `resolve_project` and `resolve_task` call them.
- `docs/memory.md`, `docs/design.md`, `CHANGELOG.md`.

## Decisions

- A review cannot move a memory from one customer to another. `docs/memory.md` Section 7 allows `customer` and `project` on `accept`, which let one call hand a customer's proposal to another customer's members. Within a customer, and between `user` scope and a customer, re-scoping works as designed. Reopen if an owner needs the move and accepts that the text and history go with it.
- The identifier check also covers `source_ref`, the `repo` of a `repository`-scoped memory, and the `reason` of a retraction outside `user` scope. The customer's members read all three. The design named only `description` and `body`.
- `accept` runs the identifier check on an unchanged memory too: a reviewer may belong to a customer its author could not see.
- An identifier the target customer also has is not a match. The design excluded only repositories, but customer names are not unique either.
- `memory_events.data` holds ids, flags and field names, never text, because an accepted memory can change scope and keeps its events.
- The actor's `kind`, `intake` and `can_accept` are read again in the write transaction. `record_attempt` clears `can_accept`, and a request that authenticated before that still carries the old value.
- `source_ref` of a task is stored as the task's current ref, so a ref under a merged project's key is stored under the destination's.
- `U+00AD`, `U+061C`, `U+180E` and `U+2061..U+2064` were added to the refused characters. A soft hyphen inside a customer's name hides it from the identifier check.

## Ruled out

- Returning `stale: false` from `get_memory` until Memory 3: it would state something not computed. `needs_verification` and `stale_reason` are returned as stored. Reopen with Memory 3.
- Using `memories.rowid` as the `memories_fts` rowid, to avoid a scan when an accept changes the text: `VACUUM` may renumber the rowids of a table without an `INTEGER PRIMARY KEY`, and backups use `VACUUM INTO`. Reopen if the scan shows up in a measurement; a map table like `knowledge_fts_rowids` would do it.

## Verification

- `crates/autobahn-server/tests/memories.rs`: 32 tests, with one or more for each attempt of Cases A and B, all scopes and tiers, merged projects, concurrent replacement and retraction.
- Mutation check: 16 rules in `memories.rs` were broken one at a time, and each failed at least one test. Dropping the customer filter fails `a_customers_memory_is_hidden_from_everyone_else`; dropping the `user_id` filter fails `a_user_scoped_memory_is_hidden_from_every_other_user`; dropping the human-only rule fails `only_a_person_activates_retracts_or_replaces_an_owner_rule` and `case_a3_generic_text_at_user_scope_waits_for_the_person`.
- `cargo fmt --all -- --check`, `cargo clippy --locked --workspace --all-targets -- -D warnings`, `cargo test --locked -p autobahn-server`.

## Left to do

Memory 3 onward (`docs/memory.md` Section 10, items 3 to 13). Memory 3 adds conflict detection, `stale`, `verify` and `flag_stale`; Memory 4 adds the MCP tools.
