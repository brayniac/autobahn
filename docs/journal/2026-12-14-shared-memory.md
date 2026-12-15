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

Design a shared memory layer in autobahn so durable facts, operational rules,
and preferences are shared across Claude Code, Codex, pi, Antigravity, and
machines instead of diverging across per-machine local directories, while
enforcing customer visibility, owner approval for owner and user-wide rules,
intake gating against untrusted content, staleness tracking, capped delivery to
headless workers, and statistically valid measurement.

## Current result

Design revised in `docs/memory.md` (linked from `docs/design.md`, "Data model"
and "Docs and concurrency") after round-1 design review (commit `2c7261f`) and
owner/lead decisions on 2026-12-14. Outcome open: waiting for round-2 design
review and owner answers to the four remaining open questions in `docs/memory.md`
section 11 before filing the 12 implementation PRs. No Rust code or SQLite
migration was added.

Summary of the revised design in `docs/memory.md`:

- **Record (`NNNN_memories.sql`, migration number not hardcoded)**: dedicated
  `memories`, `memories_fts` (retaining all statuses so search and
  re-introduction checks cover retracted and superseded rows), `memory_events`,
  and `attempt_memories` (with `delivered` flag), plus `attempts.memory_arm`,
  `attempts.memory_fetch_status`, and `tasks.lease_suppress_memories`. Includes
  SQLite triggers enforcing project-customer consistency, source-task-customer
  consistency, active-memory actor gates (`kind = 'human'` for `owner` and
  `user`), and supersession validity/acyclicity, alongside an explicit table of
  schema-enforced versus service-only invariants. Specifies
  `normalize_project_repo` so `projects.repos` (`owner/name`, migration 0013)
  compares equal with normalized clone URLs (`normalize_url` in
  `crates/autobahn-client/src/git.rs`).
- **Visibility and approval**: `customer`, `project`, and `repository` (keyed by
  `(customer_id, repo_norm)`) filter through `push_visible`
  (`crates/autobahn-server/src/service/mod.rs`); `user` scope filters strictly
  by `user_id` (ignoring `is_admin`, so `viewer()` in
  `crates/autobahn-server/src/web/mod.rs` sees none). Cross-customer identifier
  checking applies to every scope against other visible customers, and
  `source_task_id` must belong to the target customer. Only a `kind = 'human'`
  login via `autobahn-client memory-approve` (or `sudo autobahn-admin
  memory-approve`) can activate, verify, supersede, or retract an
  `authority = 'owner'` memory or activate/retract a `scope = 'user'` memory.
  The threat model states plainly that an unsandboxed shell-capable agent under
  `$USER` can read a static `0600` token file unless the human token or SSH key
  requires interactive confirmation.
- **Write rules and untrusted content**: reuses `actors.intake` and
  `actors.can_accept` (`0014_intake_gate.sql`, `Service::record_attempt` in
  `crates/autobahn-server/src/service/training.rs`); `dispatch` checks
  `whoami`'s `actor.can_accept` before claiming to close the first-run window
  for worker tokens created without `--worker` (`docs/design.md`, "Intake
  gate"). `verify` and `flag_stale` are refused for workers and held actors;
  `verify` on `owner` memories is human-only. Explicitly accepts the trade-off
  that a trusted interactive agent labeling an untrusted web page as
  `source_kind = 'conversation'` can write an active `agent`-authority
  customer/project/repo memory, bounded by actor/scope limits and separate
  read-time framing (`<autobahn-owner-rules>` to follow versus
  `<autobahn-agent-memories>` as reference data to verify against code).
  Retracting a replacement `M2` does not reactivate `M1`; retracting an already
  `superseded` row is refused with `Error::Conflict`.
- **Staleness**: per-type verification intervals; task-completion staleness is
  restricted to memories explicitly flagged `expires_with_source_task = 1`.
  `authority = 'owner'` rules stay in Tier 1 even when stale and surface to the
  owner via `project_brief.inbox.stale_owner_memories`, one aggregated
  `attention` item per scope, and `memory-pending --include-stale`.
- **Delivery and local files**: `GET /api/memories/context` serves `pickup`,
  `dispatch`, and `sync` surfaces (returning `409 Conflict` on ambiguous shared
  repos for `sync`, and `max_prompt_sources` so clients never exceed an older
  server's limit), with a 5-second timeout and graceful 404/error degradation.
  Measured prompt bounds in `crates/autobahn-client/src/dispatch.rs` (`TPL_TAIL`
  2,674 B + `TPL_EXPERIMENT` 1,848 B = 4,522 B; `EXPERIMENT_SKILL` 10,760 B;
  `MAX_HANDOFF_BYTES` 65,536 B; `MAX_ARG_PROMPT` 98,304 B) back the 8 KiB / 20
  memory cap, with reverse-priority memory trimming before refusing argv-mode
  prompts over `MAX_ARG_PROMPT`. Notes that changing memories changes
  `prompt_sha256` and prevents standalone cross-retry `dpo_attempts.jsonl`
  pairing (`crates/autobahn-server/src/dataset.rs`), while `attempt_groups`
  snapshots one memory list per group. `memory-import` uses
  `source_kind: "import"`, supports `--default-type`, and performs single-batch
  owner confirmation. `memory-sync` keys caches on
  `sha256(project_key + "\0" + repo_norm)`.
- **Measurement**: Stage 1 (primary go/no-go gate, Task 8) replays 15–20 past
  rejected tasks (3 runs each: No-memory, A-vs-A Noise floor, With-memory +
  distractors, Placebo) with deterministic failure-recurrence checks, avoiding
  the review-verdict noise measured in
  `docs/journal/2026-12-02-review-panel-experiment.md`. Stage 2 (secondary live
  monitor, Task 12) runs a 50/50 holdout recording selection in both arms
  (`delivered = 0` on Control), suppressing Control MCP memory reads via
  `tasks.lease_suppress_memories` (for `concurrency = 1` workers), and defining
  decision rules for success, failure, and the middle zone.

## Decisions

- **Owner (2026-12-14)**: Keep full scope (all four scopes, three MCP tools,
  local read-only cache, and import) rather than a smaller first version.
- **Owner (2026-12-14)**: Only the owner (under `actors.kind = 'human'`) may
  activate an `authority = 'owner'` memory; any agent, trusted or not, can only
  propose one. Replaces Option A of earlier Open Question 1.
- **Lead (2026-12-14)**: Extend the same `actors.kind = 'human'` activation
  requirement to `scope = 'user'` memories because they reach every customer's
  work.
- Dedicated `memories` table + `memory_events` + `attempt_memories`, keeping
  `docs` for long-form documents (`docs/memory.md`, section 1) and `AGENTS.md`
  for public repository conventions (`docs/memory.md`, Problem and proposal).
- Key `repository` scope on `(customer_id, repo_norm)` and local caches on
  `sha256(project_key + "\0" + repo_norm)` so shared upstream repositories never
  mix customers (`docs/memory.md`, sections 1, 2, 8).
- Separate `<autobahn-owner-rules>` and `<autobahn-agent-memories>` prompt
  blocks (`docs/memory.md`, section 4).
- Server-only writes with read-only local `MEMORY.md` cache and hash tamper
  recovery instead of two-way sync (`docs/memory.md`, section 8).
- Two-stage measurement: Stage 1 targeted replay experiment as primary gate
  (Task 8), followed by optional Stage 2 live 50/50 holdout (`docs/memory.md`,
  section 9).

## Ruled out

- **Smaller first version (project-only scope, fewer tools, no cache/import)**:
  offered and declined by the owner on 2026-12-14. *Reopen condition*: only if
  owner asks to cut scope after Stage 1 results.
- **Letting a trusted agent set `authority = 'owner'` or activate `scope = 'user'`
  memories**: ruled out by owner and lead on 2026-12-14. *Reopen condition*:
  only by explicit owner decision if interactive CLI approval proves unusable.
- **Before/after comparison or a 30-task/arm live acceptance trial as the main
  measurement**: before/after is confounded by model and task-mix changes; 30
  tasks/arm has only 12–14% power for a +10 percentage point acceptance lift
  (80% power needs 294–388 tasks/arm). *Reopen condition*: none for 30/arm on
  binary acceptance; Stage 2 reaches 80% power only near 300+ tasks/arm.
- **Repository files (`AGENTS.md`) alone**: cannot hold customer-private facts
  in public repositories, cross-repo `user`/`customer` rules, or per-fact
  staleness/supersession without git churn, and `--no-context-files` workers do
  not auto-load them. *Reopen condition*: none; `AGENTS.md` remains the place
  for stable public repo conventions.
- **Storing memories in `docs` under `memory/` with YAML frontmatter**:
  `docs.customer_id` is `NOT NULL`, `write_doc` has no held-actor gate,
  frontmatter is not SQL-indexable or FK-enforced, and memories would add noise
  to `project_brief.docs`, `recent_activity`, and `export`. *Reopen condition*:
  if `docs` itself is refactored to support nullable customer scope, structured
  typed metadata, and per-doc intake gating.
- **Keying `repository` scope by `repo_norm` without `customer_id`**: leaks
  customer-specific notes whenever two customers use the same upstream repo
  URL. *Reopen condition*: only if a separate explicit public-repo knowledge
  tier is requested with human-only writes.
- **Two-way sync with local `MEMORY.md` directories**: bypasses actor auth,
  `intake = 'held'`, `can_accept`, `actors.kind = 'human'`, `authority = 'owner'`,
  and customer isolation (especially because headless Claude Code workers share
  the main checkout's auto-memory directory, `docs/design.md`, "Training data").
  *Reopen condition*: never for untrusted/agent-writable directories; revisit
  offline write queueing only if offline authoring becomes frequent and queued
  writes go through authenticated conflict checks on reconnect.
- **Auto-deleting or auto-archiving stale memories by TTL, or demoting stale
  `owner` rules out of Tier 1**: silently drops long-lived rules and owner
  preferences. *Reopen condition*: if stale memory volume degrades delivery
  quality even with the `0.5x` staleness weight on agent observations.
- **Five separate single-verb MCP tools**: adds schema tokens on every turn
  beyond the 41 existing tools in `crates/autobahn-server/src/mcp.rs`. *Reopen
  condition*: if a client needs per-tool approval prompts that cannot
  distinguish actions inside `review_memory`.
- **LLM classifier as the primary write-time prompt-injection defense**:
  bypassable by adaptive text and adds inference latency/dependency to writes.
  *Reopen condition*: as a secondary signal if `proposed` review volume becomes
  too large to triage manually.

## Review findings

Round-1 design review of commit `2c7261f` (29 items, all addressed in the
revision):
- Approval and visibility: specified the owner approval command/credential and
  honest `$USER` threat model; reworked walkthrough for `kind = 'human'`
  activation and labeled advisory checks; extended cross-customer identifier
  check and `source_task_id` customer match to every scope with a second
  walkthrough case; explicitly documented the trusted-agent `source_kind =
  'conversation'` trade-off; fixed the false claim about first-run worker
  `can_accept` (`docs/design.md`, "Intake gate") and added a pre-spawn `whoami`
  check in `dispatch`; added `verify` and `flag_stale` to the permission table.
- Staleness: restricted task-completion staleness to `expires_with_source_task =
  1`; kept `authority = 'owner'` rules in Tier 1 when stale and defined owner
  re-check prompts.
- Delivery: split `<autobahn-owner-rules>` and `<autobahn-agent-memories>`;
  fixed template size arithmetic from `dispatch.rs` (`TPL_TAIL` +
  `TPL_EXPERIMENT` = 4,522 B) and specified reverse-priority `MAX_ARG_PROMPT`
  trimming; corrected the `claim_task` renewal rationale (`supervisor.rs` calls
  `log_progress`); specified 404/timeout/error degradation and
  `max_prompt_sources` compatibility; documented `prompt_sha256` /
  `dpo_attempts.jsonl` effect (`dataset.rs`).
- Record and tools: added all triggers to the SQL block and listed schema- vs
  service-enforced invariants; removed hardcoded migration `0020`; specified
  `normalize_project_repo` for `projects.repos` `owner/name`; retained all rows
  in `memories_fts` so search and re-introduction checks agree; specified
  retracting a replacement and refusing retraction of a `superseded` row; added
  `author` and `tainted` to `SearchKnowledgeArgs`.
- Local files: fixed `memory-import` `source_kind` (`"import"`), batch owner
  confirmation, and `--default-type`; defined `GET /api/memories/context` for
  `surface=sync` and `(project, repo)` cache keying/disambiguation.
- Measurement and plan: rewrote Section 9 around Stage 1 targeted replay (citing
  `docs/journal/2026-12-02-review-panel-experiment.md`) and properly powered
  Stage 2 with Control selection recording and MCP read suppression; split
  Section 10 into 12 PRs with Stage 1 early and `memory-import` before disabling
  local auto-memory; separated problem from proposal, marked Claude Code auto-
  memory details as unverified, fixed inaccurate citations (`model-scorecard.md`
  and `docs/agents.md`), removed metaphors/idioms, and replaced LaTeX with plain
  text.

## Left to do

- Round-2 design review of `docs/memory.md` and owner answers to the four open
  questions in section 11.
- Execute Tasks 1–7 and run Stage 1 targeted replay (Task 8) before proceeding
  to Tasks 9–12.
- Verify Claude Code's local memory file format and auto-memory disable setting/
  env var, Codex's per-tool approval override support, and Antigravity's MCP/
  skill config paths during Tasks 9 and 11 (not settled in autobahn's code).
