---
status: shipped
opened: 2026-12-15
updated: 2026-12-15
task: AB-1082
branch: task/ab-1082
prs: []
---

# Memory 3: conflict detection and staleness

Third of the 13 tasks of `docs/memory.md` Section 10 (AB-585). Follows [Memory 2](2026-12-15-memory-service.md) (AB-1081, `010439f4`), which added the write, review and read methods.

## Goal

Refuse a memory that repeats or contradicts one its readers already get, or that repeats a retracted one, unless the caller says why; mark memories that need checking again. Lexical search only, and no disclosure of a memory the caller cannot read.

## What changed

- `crates/autobahn-server/src/service/memory_similarity.rs`: compares two texts, with no database access.
- `crates/autobahn-server/src/service/memory_conflicts.rs`: candidate queries, the refusal, and the record of what was overridden.
- `crates/autobahn-server/src/service/memories.rs`: `allow_similar` and `distinct_reason` on write and accept, `stale`, `verify`, `flag_stale`, `source_task_closed`.
- `crates/autobahn-server/src/service/tasks.rs`: `update_task`, `complete_task` and `release_task` call `source_task_closed`.
- `docs/memory.md`, `docs/design.md`, `CHANGELOG.md`.

## How the thresholds behaved

Measured on `crates/autobahn-server/tests/fixtures/memory_pairs.tsv`: 58 invented pairs, one sentence or two each. The comparison rule was chosen on set 1. Set 2 was written after that, and one change was made because of it (`on` counts as affirmative only against `off`), which removed one false contradiction from set 2 and none from set 1. The list of units was also narrowed to known ones afterwards, which changed no count. The pairs are short and written by one author, so the rates say little about real memories; the unit test `counts_on_the_invented_pairs` asserts them so that a change to a threshold or word list shows up.

| Set | Pairs | J | C | Near-duplicate (`J >= 0.70` or `C >= 0.85`) | Contradiction, rule as first designed | Contradiction, rule as shipped |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | 5 that say the same | 0.56 to 0.88 | 0.90 to 1.00 | 5 | 0 | 0 |
| 1 | 11 that contradict | 0.22 to 0.71 | 0.40 to 0.83 | 2 | 11 | 11 |
| 1 | 16 that do neither | 0.10 to 0.44 | 0.20 to 0.67 | 0 | 10 | 3 |
| 2 | 12 that contradict | 0.11 to 0.67 | 0.33 to 1.00 | 2 | 9 | 8 |
| 2 | 14 that do neither | 0.00 to 0.29 | 0.00 to 0.50 | 0 | 6 | 2 |

- The near-duplicate thresholds separate the two groups with room on both sides, and are unchanged from the design. Containment is needed for a memory that repeats one sentence of a longer one (J 0.56, C 1.00).
- Contradicting pairs have the same J as unrelated ones, so J alone cannot find them.
- Of the 4 contradictions missed in set 2, 2 have J above 0.30 and are returned in `possible_conflicts`; 2 are not reported ("Commits must not use `--no-verify`" against "Pass `--no-verify` when you commit generated files").
- The 5 false contradictions are facts of one shape about different things (Postgres on port 5433, Redis on port 6380) or a `not` and a `must` in sentences that share two of their few nouns. The caller has to retry with a `distinct_reason`.
- A memory of 5 or fewer distinct words can be contained in a long one by accident. Not measured. `allow_similar` alone overrides it.

## Decisions

- Contradictions are judged sentence by sentence. The design applied "one has `not`, the other has `use` or `must`" to whole memories, which flagged 16 of the 30 unrelated pairs; by sentence, with numbers compared only in the same unit, it is 5, for one more missed contradiction (20 to 19 of 23). Reopen with false refusals or missed contradictions from real use.
- `knowledge_fts_query` of `service/docs.rs` is reused for quoting, stopwords and the `OR` query, and its word splitting is now `knowledge_words`, which the similarity also uses. It does not fit in two places. It takes the first 64 words in text order, so `Analysis::query_text` picks 20 words first (identifiers and numbers, then the longest). It matches prefixes, which is right for a person's query and only widens the candidates here: similarity is computed on whole words afterwards.
- The design's `bm25(memories_fts, 2.0, 1.0)` weighted the unindexed `memory_id` column and gave `description` the weight of `body`. It is `bm25(memories_fts, 0.0, 2.0, 1.0)`.
- The design split words on characters other than ASCII letters, which finds no duplicate in text in another script. Letters of any script are kept.
- Two memories are compared when some reader gets both. The design said "matching project and repository scopes" without saying what matches across scopes: a project matches the repositories listed on it, and a customer's memory matches everything of that customer.
- Every accept is compared, not only one that edits the text. Proposals are not compared with each other, so two workers' copies of one fact would both become active. `review_memory` therefore takes `allow_similar` and `distinct_reason`, and skips what the author already overrode while the text is unchanged.
- `distinct_reason` is stored in `memory_events.data`, the one exception to "ids and flags only" of Memory 2. The reviewer of a re-added fact needs it and the schema has no column for it. An accept runs the identifier check on it again.
- `release_task` can close a task too, so it expires memories like the two methods the design named.
- A temporary memory activated after its task closed is stale at once. Workers' proposals are usually accepted after the task is done, and the design flagged only memories active at that moment, so those would never have expired.
- A `flag_stale` reason is refused if it names another customer, at `user` scope too, or has an instruction-override phrase. It is delivered with the memory, and an agent may flag an owner rule.
- `stale` is computed in SQL by one function, `push_stale`, so that the filters and counts of Memory 4 and 5 can use the same condition.

## Ruled out

- Excluding from the retracted check a text that contradicts the retracted one, so that a correction written after a retraction passes: a repeat with one changed word would pass as well. Replacing with `supersedes_id` needs no override. Reopen if people retract and rewrite instead.
- Converting units (`500 ms` against `5 s`): no test pair needed it. Reopen with a missed contradiction of this kind.

## Verification

- `tests/memories.rs`: 19 new tests (51 in all), and 6 unit tests in `memory_similarity.rs`. `a_conflict_with_a_memory_the_caller_cannot_read_is_not_disclosed` covers another customer's active and retracted memories and another user's own memories, for a member, an agent and an admin.
- Mutation check: 38 changes to the rules, one at a time. 35 failed a test at once. One (the memory-level anchor condition) got a new test. The other two are the customer or user filter's overlap with `push_memory_visible`: each hides what the other does, and removing both fails the disclosure test.
- The existing tests of Memory 2 write one text many times, so their helper now passes `allow_similar`.
- `cargo fmt --all -- --check`, `cargo clippy --locked --workspace --all-targets -- -D warnings`, `cargo test --locked -p autobahn-server`.

## Left to do

- Memory 4 onward (`docs/memory.md` Section 10, items 4 to 13). Memory 4 is [2026-12-15-memory-mcp-tools](2026-12-15-memory-mcp-tools.md).
- `docs/memory.md` Section 5 has `get_memory` and `attention` show a pending replacement of a memory. No item of Section 10 lists the `get_memory` part, and it is not built.
- `tasks.lease_suppress_memories` (item 5) has to leave the quoted memories out of a refusal; `Conflicts::check` writes that text.
