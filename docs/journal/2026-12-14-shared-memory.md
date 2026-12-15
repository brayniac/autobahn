---
status: open
opened: 2026-12-14
updated: 2026-12-14
task: AB-585
branch: task/ab-585
prs: []
---

# Shared memory: record, write rules and delivery to agents

## Goal

Design a shared memory layer in autobahn so facts, preferences, and operational
rules are shared across Claude Code, Codex, pi, Antigravity, and machines
instead of diverging in per-machine local markdown directories, while enforcing
customer visibility, intake gating against prompt injection, staleness
tracking, capped delivery to headless workers, and objective measurement.

## Current result

Design written in `docs/memory.md` and linked from `docs/design.md` ("Data
model" and "Docs and concurrency"). Outcome open: waiting for owner review and
answers to the five open questions in `docs/memory.md` section 11 before filing
the eight implementation PRs. No Rust code or SQLite migration was added.

Summary of the design in `docs/memory.md`:

- **Record (`0020_memories.sql`)**: dedicated `memories`, `memories_fts`,
  `memory_events`, and `attempt_memories` tables rather than storing memories
  in `docs` (`crates/autobahn-server/migrations/0001_init.sql`,
  `crates/autobahn-server/src/service/docs.rs`). Supports four scopes (`user`,
  `customer`, `project`, `repository`), four types (`user`, `feedback`,
  `project`, `reference`), orthogonal `authority` (`owner` vs `agent`),
  provenance (`source_kind`, `source_ref`, `source_task_id`, `author_actor_id`,
  `author_model`), `last_verified_at` / `needs_verification`, and
  `supersedes_id` / `superseded_by` chains. Rows are never hard-deleted.
- **Visibility**: `customer`, `project`, and `repository` (keyed by
  `(customer_id, repo_norm)`) filter through `push_visible`
  (`crates/autobahn-server/src/service/mod.rs`); `user` scope filters strictly
  by `user_id` (ignoring `is_admin`, so the unauthenticated web UI `viewer()`
  in `crates/autobahn-server/src/web/mod.rs` sees none). Cross-customer leakage
  via `user` scope is stopped by type-scope rejection, worker/held-actor
  prohibition, customer/project/repo identifier linting, and mandatory proposal
  gating on all agent writes to `scope = 'user'`.
- **Write rules and untrusted content**: reuses `actors.intake` and
  `actors.can_accept` (`0014_intake_gate.sql`, `Service::record_attempt` in
  `crates/autobahn-server/src/service/training.rs`). Held actors and headless
  workers (`can_accept = 0`) can only propose memories; URL-sourced agent
  writes land `proposed` with `tainted = 1`. Acceptance requires a trusted
  `can_accept` actor passing the `updated_at` read (matching `accept_task` in
  `crates/autobahn-server/src/service/tasks.rs`). Lexical write-time conflict
  detection uses FTS5 + BM25, token Jaccard/containment, and anchor
  polarity/value checks. Delivered memories are wrapped in an escaped
  `<autobahn-memories>` data block; `memory-retract-actor` and `memory-impact`
  support post-incident quarantine and blast-radius audits.
- **Delivery and measurement**: `project_brief` returns up to 40 index entries
  in `brief` (full bodies up to 8 KiB in `full`); `pickup` and `render_prompt`
  (`crates/autobahn-client/src/dispatch.rs`) deliver up to 8 KiB (20 memories)
  selected by standing owner feedback rules plus BM25 task relevance—bounded by
  32K local gateway context windows (`docs/agents.md`), `MAX_ARG_PROMPT`
  (96 KiB in `dispatch.rs`), `MAX_HANDOFF_BYTES` (64 KiB in
  `service/handoffs.rs`), and Claude Code's 10,000-character hook cap.
  Delivered memory IDs are stored in `attempt_memories` for every project so
  50/50 per-task randomized A/B evaluation runs over `attempts`, `reviews`, and
  `model_scorecard` (`crates/autobahn-server/src/service/scorecard.rs`).
- **Tools and local files**: three new MCP tools (`write_memory`,
  `review_memory`, `get_memory`) plus extensions to `search_knowledge`,
  `project_brief`, `attention`, and `pickup`. Server is the single writable
  store; `autobahn-client memory-sync` writes a read-only local cache for
  offline reads and session start, and `memory-import` migrates existing
  markdown memory directories.

## Decisions

- Dedicated `memories` table + `memory_events` + `attempt_memories`, keeping
  `docs` for long-form documents (`docs/memory.md`, section 1).
- Key `repository` scope on `(customer_id, repo_norm)` rather than `repo_norm`
  alone so two customers referencing one upstream repo never share memories
  (`docs/memory.md`, sections 1–2).
- Gate all worker (`can_accept = 0`), held (`intake = 'held'`), URL-sourced,
  and agent `user`-scoped writes behind `status = 'proposed'` + `updated_at`
  acceptance (`docs/memory.md`, sections 2–4).
- Cap full-body delivery at 8 KiB / 20 memories with Tier 1 standing owner
  rules (up to 4 KiB) + Tier 2 BM25 task relevance (`docs/memory.md`, section
  6).
- Server-only writes with read-only local `MEMORY.md` cache and hash tamper
  detection instead of two-way sync (`docs/memory.md`, section 8).
- Primary measurement via stratified 50/50 per-task randomized holdout with
  local Claude Code auto-memory disabled on both arms (`docs/memory.md`,
  section 9).

## Ruled out

- **Storing memories in `docs` under `memory/` with YAML frontmatter**:
  `docs.customer_id` is `NOT NULL`, `write_doc` has no held-actor gate,
  frontmatter is not SQL-indexable or FK-enforced, and memories would bloat
  `project_brief.docs`, `recent_activity`, and `export`. *Reopen condition*: if
  `docs` itself is refactored to support nullable customer scope, structured
  typed metadata, and per-doc intake gating.
- **Keying `repository` scope by `repo_norm` without `customer_id`**: leaks
  customer-specific notes whenever two customers use the same upstream repo
  URL. *Reopen condition*: only if a separate explicit "public/shared repo
  knowledge" tier is requested with human-only writes.
- **Two-way sync with local `MEMORY.md` directories**: bypasses actor auth,
  `intake = 'held'`, `can_accept`, `authority = 'owner'`, and customer
  isolation (especially because headless Claude Code workers share the main
  checkout's auto-memory directory, `docs/design.md`, "Training data").
  *Reopen condition*: never for untrusted/agent-writable directories; revisit
  offline write queueing only if offline authoring becomes a frequent workflow
  and queued writes go through authenticated conflict resolution on reconnect.
- **Auto-deleting or auto-archiving stale memories by TTL**: silently drops
  long-lived safety rules and owner preferences. *Reopen condition*: if stale
  memory volume causes measured delivery degradation even with the `0.5x`
  staleness ranking weight.
- **Five separate single-verb MCP tools (`write_memory`, `accept_memory`,
  `retract_memory`, `verify_memory`, `list_memories`)**: adds unnecessary tool
  schema tokens to every session turn when `review_memory` + `search_knowledge`
  cover lifecycle transitions and filtered listing. *Reopen condition*: if a
  client needs per-tool approval prompts that cannot distinguish `verify` from
  `accept`/`retract` inside `review_memory`.
- **LLM classifier as the primary write-time prompt-injection defense**:
  bypassable by adaptive text and adds inference latency/dependency to writes.
  *Reopen condition*: as an optional secondary signal if `proposed` review
  volume from held/worker actors becomes too large to triage manually.
- **Paired 2-slot `attempt_groups` as the initial A/B control**:
  `attempt_groups` (`crates/autobahn-server/src/service/groups.rs`) pins one
  `prompt_sha256` across all slots and doubles worker spend per measured task.
  *Reopen condition*: if the owner chooses Option C in `docs/memory.md` section
  11 question 4.

## Left to do

- Owner review of `docs/memory.md` and answers to the five open questions in
  section 11.
- File and execute the eight implementation PRs in `docs/memory.md` section 10
  once the owner approves the design.
- Verify Claude Code's exact auto-memory disable setting name, Codex's per-tool
  approval override support, and Antigravity's MCP/skill config paths during
  implementation PRs 5 and 7 (not settled in autobahn's code).
