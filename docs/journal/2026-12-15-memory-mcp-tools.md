---
status: shipped
opened: 2026-12-15
updated: 2026-12-15
task: AB-1083
branch: task/ab-1083
prs: []
---

# Memory 4: MCP tools, and memories in search_knowledge

Fourth of the 13 tasks of `docs/memory.md` Section 10 (AB-585). Follows [Memory 3](2026-12-15-memory-conflicts.md) (AB-1082, `9ba32500`). The `sources` argument it extends came with [handoffs and reviews in search](2026-12-15-knowledge-search-handoffs-reviews.md) (AB-583).

## Goal

Let agents write, review, read and find shared memories over MCP, without changing what existing `search_knowledge` callers get for the other sources, and without showing a person's own memories to anyone else, the web UI included.

## What changed

- `crates/autobahn-server/src/mcp.rs`: `write_memory`, `review_memory`, `get_memory`, and the new arguments of `search_knowledge`.
- `crates/autobahn-server/src/service/memory_search.rs`: which memories match, and their hits.
- `crates/autobahn-server/src/service/docs.rs`: `Service::search` with `KnowledgeQuery`; `search_knowledge` and `search_knowledge_sources` call it.
- `crates/autobahn-server/src/model.rs`, `brief.rs`, `crates/autobahn-types/src/memory.rs`: `MemoryHit`, `MemoryView`, `MemoryStatus`.
- `docs/memory.md`, `docs/design.md`, `CHANGELOG.md`.

## Decisions

- **Memories alternate with the other sources, whose best hit is first.** BM25 depends on the row count, word frequencies and text lengths of its table, so scores from `memories_fts` and `doc_sections_fts` cannot be sorted together. Rank within a list is the only thing both have. Going first with the others keeps the first hit of a search that finds any of them as it was. The cost is that a weak memory match takes a place from a better doc, up to half of `limit`. How often that happens is not measured: there are no real memories yet. Reopen with recorded searches where memories that do not help displace docs that do.
- **`memory` in `sources`, no `kinds`.** The design predates `sources`. Two arguments for one choice would need a rule for when they disagree.
- **A memory filter leaves other sources out, and is refused beside one.** `search_knowledge(status: ["proposed"])` in the design implies memories only. Ignoring the filter for docs would return hits the caller asked to exclude.
- **`project` covers the memories that apply in the project**, beyond `scope = 'project'`: also its repositories', its customer's and the caller's own. This is the set Section 6 delivers, and a caller who passes the project would otherwise miss a customer-wide rule with no sign of it. `scope` narrows it. The conflict check already had the query (`memory_conflicts::Domain`).
- **Memory fields are in a nested `memory` object.** `status` at the top level is already the status of a journal entry, and `superseded` is a value of both.
- **`customer` is left out for a `user`-scoped memory**, as `path` is for handoffs. Making it nullable would have changed the type for every hit.
- **No `updated_at` in a hit.** `accept` requires it as a sign that the reviewer read the memory, and a brief hit has no body.
- **A conflict refusal still quotes the existing memory's body.** It is an error rather than a result, and Section 3 requires it so that the caller can compare. The acknowledgements have no body.
- `GET /api/search` gets the source and no filters. No caller in this repository needs them.
- The server's MCP instructions do not mention memories. Telling agents when to write one belongs with the skills and hooks (item 11).

## Ruled out

- **Sorting by score after scaling each list to 0..1**: the best hit of each list gets 1 however poor it is, so a score still says nothing about the other list. Reopen if memories move into `doc_sections_fts`.
- **Moving memories into `doc_sections_fts`**: one table gives comparable scores, but the conflict check ranks memories among memories in every status, and those rows would have to be kept out of every other query. Reopen with the displacement above.
- **All memories before the other hits**: ten weak matches would hide every doc.

## Verification

- `tests/memory_search.rs` (8 tests), 3 new tests in `tests/mcp.rs`, 1 in `tests/web.rs`, 1 in `web/mod.rs`.
- Mutation check: 21 rules changed one at a time. 20 failed a test. The other, the visibility filter where candidates are selected, was hidden by the same filter where text is read; without it hidden memories take up places in `limit`. `a_memory_is_found_only_by_those_who_may_read_it` now fails without it.
- The existing `search_knowledge` tests pass; `tests/knowledge_search.rs` has one added `match` arm for the new source.
- `cargo fmt --all -- --check`, `cargo clippy --locked --workspace --all-targets -- -D warnings`, `cargo test --locked -p autobahn-server`.

## Left to do

- Memory 5 onward (`docs/memory.md` Section 10, items 5 to 13). Item 5 hides memories from these tools while a lease has `lease_suppress_memories`.
- `search-eval` asks for docs only, so it does not measure the order of memories.
