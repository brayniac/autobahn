---
status: shipped
opened: 2026-12-16
updated: 2026-12-16
task: AB-1086
branch: task/ab-1086
prs: []
---

# Memory 7: deliver memories in pickup and dispatch, off by default

Seventh of the 13 tasks of `docs/memory.md` Section 10 (AB-585). Follows [Memory 5](2026-12-15-memory-context.md) (AB-1084, `51342b58`) and [Memory 6](2026-12-16-memory-approval.md) (AB-1085, `d37e766f`).

## Goal

Wire `autobahn-client`'s `pickup`, `dispatch`, and `attempt_groups` to fetch shared memories from `GET /api/memories/context` behind an off-by-default `[memory] enabled = false` switch in `client.toml`, render owner rules and agent observations in separate tag-escaped blocks via `ContextMemory::render`, trim argv-mode prompts and `prompt_sources` within server/OS limits, degrade gracefully on 404 or a 5-second timeout, refuse headless workers with `can_accept = true`, gate delivery on Section 4's MCP configuration checks (excluding Codex and Antigravity until equivalent checks exist), and record delivered memories on attempts.

## What changed

- `crates/autobahn-client/src/config.rs`: `MemoryConfig { enabled: bool }` (default `false`, `deny_unknown_fields`) under `Config.memory`.
- `crates/autobahn-client/src/tracker.rs`: `Tracker::get_with_timeout` with RFC 3986 query percent-encoding, hard wall-clock deadline, at most one retry on 5xx/transport errors, and immediate non-retry return on 4xx (including 404).
- `crates/autobahn-client/src/memory.rs`: `fetch_context` (5-second total timeout, 1 retry, 404 -> `Unsupported`, other errors -> `Error`), `check_worker_can_accept`, `check_worker_mcp_isolation` (`claude-code`, `pi`, `codex`, `antigravity`/`agy`/unknown), `render_memory_blocks` / `PromptMemories` using `autobahn_types::memory::ContextMemory::render`, `prepare_dispatch_memories` (`MAX_ARG_PROMPT` reverse-priority trimming and `max_prompt_sources` cap), and `PickupMemories`.
- `crates/autobahn-client/src/lib.rs`, `mcp.rs`: `PickupArgs::memory_enabled` (read from `dispatcher.current_config().memory.enabled` in `Mcp::pickup`), `PickupResult.memories` and `memory_warnings` (omitted when off; identical across `detail: "brief"` and `"full"`).
- `crates/autobahn-client/src/dispatch.rs`, `groups.rs`, `jobfiles.rs`, `supervisor.rs`:
  - Pre-claim `can_accept = true` refusal in `dispatch_with` and `check_group_worker` (always active, regardless of `[memory] enabled`).
  - `render_prompt_with_memories` inserting `<autobahn-owner-rules>`, `<autobahn-agent-memories>`, and omitted-count footer between `TPL_HANDOFF` and `TPL_EXPERIMENT`/`TPL_TAIL`; `render_prompt` unchanged byte-for-byte; `prompt_template_version_of` updated with memory-block and footer sentinels (`7d032a2fcd83d0c35630b19e41ed5210b97ba7d130498da3ee620d563e082537`).
  - `JobOptions::memory_enabled: Option<bool>` override for the Stage 1 replay harness.
  - `Spec` and `GroupFile` store `delivered_memories`, `memory_arm` (`AlwaysOn`), and `memory_fetch_status` (defaulted and `skip_serializing_if` for backwards compatibility); `supervisor.rs` uploads them on `NewAttempt`.
  - `dispatch_group` snapshots memories once at `create_group` when every worker in the group passes the MCP check (skipping memories for all slots if any worker is ineligible so all slots share `prompt_sha256`); `add_slots` refuses adding an ineligible worker when the group's prompt carries memories.
- `crates/autobahn-client/tests/memory_delivery.rs` (14 integration tests) and `crates/autobahn-client/src/memory.rs` (6 unit tests); updated test worker token setup in `tests/dispatch.rs`, `tests/supervisor.rs`, and `tests/interrupt.rs` to set `can_accept: false`.
- `docs/memory.md`, `docs/design.md`, `CHANGELOG.md`.

## Decisions

- **Client-side trim and omitted-rule notes go to `Job.warnings` and `PickupResult.memory_warnings`, not `content_notes`.** `NewAttempt` in `autobahn-types` has no `content_notes` field (`attempts.content_notes` is populated only by `autobahn-server`), and `supervisor.rs` already reports client-side truncation notes via `Job.warnings`. Corrected `docs/memory.md` Sections 6 and 10 item 7 in this change.
- **Antigravity (`agy` / `antigravity` / `antigravity-stream-json`) receives no memories.** Matches Codex's fail-closed treatment until an equivalent MCP configuration check is verified; documented in `docs/memory.md` Section 4 and Section 10 item 7.
- **Claude Code zero-server MCP config (`{"mcpServers":{}}`) uses the no-MCP omitted footer.** Like `pi --no-mcp`, a worker with zero MCP servers cannot call `search_knowledge`.
- **Attempt group mixed eligibility skips memories for all slots.** Every slot of a group must share `prompt_sha256`, and an ineligible worker may not receive memories. `add_slots` refuses adding an ineligible worker to a group whose pinned prompt already holds memories.
- **Keep `[memory] enabled = false` as the default.** Delivery stays off until Stage 1 (Memory 8) passes and Stage 2 (Memory 12) is in place.

## Ruled out

- **Adding a client-supplied `content_notes` field to `NewAttempt`**: outside the `crates/autobahn-client` scope of item 7 and unnecessary because `memory_fetch_status = "trimmed"` already tags trimmed attempts on the server while `Job.warnings` surfaces the exact byte/ID details to the lead. Reopen if Stage 2's `memory-report` needs per-attempt dropped rule IDs stored server-side.
- **Delivering memories to `agy` or `codex` without verifying MCP config isolation**: risks letting a headless worker invoke profile-owned `can_accept = 1` MCP tools or bypass `lease_suppress_memories` in Stage 2. Reopen once an equivalent verified isolation check exists for each CLI.

## Mutation check

15 single-site mutations applied and reverted against the new unit and integration tests:
- 14 caught on the first run (`memory_enabled` gate, `can_accept` in `dispatch` and `groups`, Antigravity exclusion, Claude Code token match, pi `--no-mcp`, Codex exclusion, Tier 1 `created_at` vs `last_verified_at` order, Tier 2 before Tier 1 drop order, `max_prompt_sources` cap, 404 no-retry, 503 max-1-retry, `supervisor.rs` upload of `delivered_memories`, `add_slots` MCP check).
- 1 mutation initially survived (`--strict-mcp-config` check in `memory::tests::claude_mcp_check_accepts_zero_servers_or_workers_autobahn_http_only`) because `{prompt}` immediately followed `--mcp-config <cfg>` and triggered the relative-path error first; fixed the test to place `--verbose` before `{prompt}` and assert the exact expected error substring on every row, after which the mutation failed as expected.

## Verification

- `cargo fmt --all -- --check`: pass
- `cargo clippy --locked --workspace --all-targets -- -D warnings`: pass
- `ulimit -n 4096 && cargo test --locked -p autobahn-client`: pass (all unit and integration tests, including 14 tests in `tests/memory_delivery.rs` and 6 unit tests in `src/memory.rs`)

## Left to do

- Tasks 8–13 of `docs/memory.md` Section 10: Stage 1 targeted replay experiment (Task 8), `memory-import` (Task 9), `memory-sync` (Task 10), hooks/skills/auto-memory disable (Task 11), Stage 2 holdout and `memory-report` (Task 12), and `export` (Task 13).
- Verify equivalent MCP isolation checks for Codex and Antigravity (`agy`) before enabling memory delivery to those workers.
