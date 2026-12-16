---
status: shipped
opened: 2026-12-15
updated: 2026-12-15
task: AB-1084
branch: task/ab-1084
prs: []
---

# Memory 5: choose memories for a task

Fifth of the 13 tasks of `docs/memory.md` Section 10 (AB-585). Follows [Memory 4](2026-12-15-memory-mcp-tools.md) (AB-1083, `9477436f`).

## Goal

Choose which shared memories a worker, a pickup or a checkout gets, with the owner's standing rules first and within a byte cap. Show a project's memories and those waiting for a person in `project_brief` and `attention`. Record what an attempt was given. Let a claim hide memories from its holder, for the Control arm of Section 9.

No client calls the endpoint yet: that is item 7.

## What changed

- `crates/autobahn-types/src/memory.rs`: the context types, `ContextMemory::render`, and what an attempt reports.
- `crates/autobahn-server/src/service/memory_context.rs`: `Service::memory_context` (`GET /api/memories/context`), the selection, and the memories of `project_brief`.
- `crates/autobahn-server/src/service/memory_attention.rs`: the kinds `proposed_memory`, `owner_rules_over_cap` and `stale_owner_memories`.
- `service/tasks.rs`: `ClaimOptions`, `claim_task_with`. `service/memories.rs`: `suppressed`, and the limit of 20 waiting proposals. `service/training.rs`: `attempt_memories`.
- `docs/memory.md`, `docs/design.md`, `README.md`, `CHANGELOG.md`.

## Offline selection test

`most_memories_a_task_needs_are_chosen` in `tests/memory_context.rs` reads `tests/fixtures/memory_selection.tsv`: 60 invented memories and 30 invented tasks, which need 47 of them. Selection is deterministic, so each row is one run. "First five" is recall when only the first five chosen count. Chance is the recall of the same number of memories chosen at random.

| Query | Handoff | Found | First five | Chosen per task | Chance |
| --- | --- | --- | --- | --- | --- |
| As shipped | none | 44 of 47 (0.936) | 39 (0.830) | 14.6 | 0.243 |
| As shipped | long, about something else | 40 of 47 (0.851) | 29 (0.617) | 19.9 | 0.331 |
| Every field the same weight | none | 44 of 47 | not recorded | | |
| Every field the same weight | long, about something else | 25 of 47 (0.532) | 12 | | |
| Identifiers and paths first, then long words | none | 44 of 47 | not recorded | | |
| Identifiers and paths first, then long words | long, about something else | 13 of 47 (0.277) | 6 | 7.9 | |

The weights were set before the corpus was first measured and were not tuned on it. The corpus was written by the same session as the selection, so these numbers show that the query survives a long handoff. They do not say what recall on real memories will be. The test fails under 0.9 (first five 0.8) without a handoff and under 0.8 (0.55) with one.

## Decisions

- **A word's weight depends on the field it is in** (title, workstream and labels 4, body and acceptance 2, handoff 1). `docs/memory.md` took identifiers and paths first. A handoff is full of paths, and they filled the 24 places (last row of the table).
- **The cap counts the rendered memory**, with `ContextMemory::render` in `autobahn-types`, which the client has to use for the blocks. Counting the bodies alone would let 20 headers go over the cap.
- **Lists by authority, with `tier` and `position` on each memory.** The two blocks of a prompt are split by authority. An owner's fact is in `owner_rules` and in Tier 2.
- **While memories are hidden, the endpoint answers without text.** The dispatcher calls it with the worker's token and has to record what the Control arm would have been given. Refusing the call would lose that record.
- **A claim can turn hiding on and cannot turn it off.** Otherwise a Control worker could claim again without the argument and read memories. The sweeper keeps the flag, so that a claim after the lease expired continues it; the holder is then the actor of the newest `task_claimed` event.
- **`review_memory` answers `NotFound` and `possible_conflicts` is empty while hidden.** `docs/memory.md` did not name them. `possible_conflicts` has descriptions.
- **The server adds the authors of delivered memories to `prompt_sources`.** The design has the client do it. The server has the authors, so an export does not depend on the client's list.
- **Rules over the cap are judged per repository.** A task gets the rules of one repository. Judged together, two repositories with 3 KiB of rules each would be reported although every worker gets all of its rules.
- **`attention` items can have no `task` and no `project`.** Item 6 planned this; the kinds here already need it. The web overview skips items without a task, because no page shows memories.
- **An unknown memory id on an attempt goes to `content_notes`.** A 4xx makes the client set the whole attempt aside.

## Ruled out

- **Cutting a long memory to fit**: half a rule can say the opposite of the rule. Reopen only if memories get a separate short form.
- **A cap on rules by last verification**: a rule the owner checked recently would push out an older one that still holds.
- **Giving the part of the cap that rules do not fit to more rules**: rules could then take all 8 KiB and leave no task-specific memory. Reopen if `owner_rules_over_cap` is common while Tier 2 is mostly empty.

## Verification

- `tests/memory_context.rs` (14 tests), `tests/memory_delivery.rs` (14), one in `tests/mcp.rs` that calls every tool that can return a memory as a worker that hides them, and two unit tests in `autobahn-types`.
- Mutation check: 36 changes to the rules, one at a time. 33 failed a test at once. Three did not: ordering rules by last verification, ranking a stale owner fact lower, and dropping the 256-byte minimum. The tests for the first two now cover them, the third has a new test, and all three changes now fail.
- `cargo fmt --all -- --check`, `cargo clippy --locked --workspace --all-targets -- -D warnings`, `cargo test --locked -p autobahn-types -p autobahn-server`, `cargo test --locked -p autobahn-client`.

## Left to do

- Items 6 to 13 of `docs/memory.md` Section 10. Item 7 makes the client fetch and send what this stores.
- Recall on real memories is not measured. There are none yet.
- Between the expiry of a lease that hides memories and the next claim, the actor can read them. The supervisor renews leases, so this needs a lapse. Reopen before Stage 2 if attempts show one.
