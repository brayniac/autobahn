---
status: shipped
opened: 2026-12-14
updated: 2026-12-17
task: AB-585
branch: task/ab-585
prs: [163]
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
and "Docs and concurrency") after round-1 design review (commit `2c7261f`),
owner/lead decisions on 2026-12-14, and round-2 design review (commit
`32ab709`). The choices in `docs/memory.md` section 11 are settled. Tasks 1 to
7 shipped, with delivery to workers off: baae4299 (#183), 010439f4 (#187),
9ba32500 (#190), 9477436f (#194), 51342b58 (#195), d37e766f (#197) and
8c48be34 (#198). Each task's entry has its verification commands and results.
Task 8 closed as no-go and Tasks 9 to 13 are canceled
([entry](2026-12-17-memory-stage1-replay.md)). The design change itself added
no Rust code or SQLite migration.

Summary of the revised design in `docs/memory.md`:

- **Record (`NNNN_memories.sql`, migration number not hardcoded)**: dedicated
  `memories`, `memories_fts` (retaining all statuses so search and
  re-introduction checks cover retracted and superseded rows), `memory_events`,
  and `attempt_memories` (with `delivered` flag), plus `attempts.memory_arm`,
  `attempts.memory_fetch_status`, and `tasks.lease_suppress_memories`. Includes
  nine SQLite triggers enforcing project-customer consistency, source-task-
  customer consistency, active-memory actor gates (`kind = 'human'` for `owner`
  and `user`, covering `user_id` updates as well), supersession validity and
  acyclicity, and refusing reversion of a referenced replacement to `proposed`,
  alongside an explicit table of trigger-checked versus service-only invariants
  (including active owner body immutability, no reviving retracted rows, no
  `DELETE`, and never naming another human as verifier). Specifies
  `normalize_project_repo` so `projects.repos` (`owner/name`, migration 0013)
  compares equal with normalized clone URLs (`normalize_url` in
  `crates/autobahn-client/src/git.rs`).
- **Visibility and approval**: `customer`, `project`, and `repository` (keyed by
  `(customer_id, repo_norm)`) filter through `push_visible`
  (`crates/autobahn-server/src/service/mod.rs`); `user` scope filters strictly
  by `user_id` (ignoring `is_admin`, so `viewer()` in
  `crates/autobahn-server/src/web/mod.rs` sees none). Cross-customer identifier
  checking applies to every scope against other visible customers (matching
  project keys as `<KEY>-<N>` or standalone upper-case keys only), and
  `source_task_id` must belong to the target customer. Only a `kind = 'human'`
  login via `autobahn-client memory-approve` (where `--batch` prints every item,
  asks confirmation, and sends only exact displayed `(id, updated_at)` pairs) or
  `sudo autobahn-admin memory-approve` can activate, verify, supersede, or
  retract an `authority = 'owner'` memory or activate/retract a `scope = 'user'`
  memory. Closing the `$USER` shell-agent risk requires closing **both** routes
  (interactive confirmation on the human token and hardware touch or uncached
  passphrase on the SSH key for `autobahn-admin`, which can also mint a human
  token; `docs/agents.md`, "Before you start").
- **Write rules and untrusted content**: reuses `actors.intake` and
  `actors.can_accept` (`0014_intake_gate.sql`, `Service::record_attempt` in
  `crates/autobahn-server/src/service/training.rs`); `dispatch` checks
  `whoami`'s `actor.can_accept` on the worker's token before claiming, and any
  Claude Code worker receiving memories or participating in Stage 2 must run
  with `--strict-mcp-config` and without the profile's MCP servers so it cannot
  call MCP servers as the lead's actor (`docs/design.md`, "Attempt groups" and
  "Maintainer" -> "The triage worker"). Headless workers and held actors are
  refused from passing `authority = 'owner'` or calling `verify`/`flag_stale`.
  Accept-a-replacement activates the new row before marking the old row
  `superseded` (verified in SQLite against all 19 migrations).
- **Staleness and delivery**: per-type verification intervals; task-completion
  staleness is opt-in (`expires_with_source_task = 1`). `authority = 'owner'`
  rules stay in Tier 1 (delivered first, up to the cap) even when stale, ordered
  by scope specificity then `created_at ASC, id ASC` (never `last_verified_at`),
  with omitted owner rule IDs reported via `omitted_owner_rule_ids`,
  `Job.warnings`, and `attention` (`owner_rules_over_cap`). `GET /api/memories/context`
  serves `pickup`, `dispatch`, and `sync` surfaces, gated behind an off-by-default
  `[memory] enabled = false` switch until Stage 1 passes.
- **Measurement**: Stage 1 (primary go/no-go gate, Task 8) screens candidates
  with no-memory batch A1 to pick 15–20 recurring tasks, then measures against
  independent baseline A2 with noise floor `|A2 - A3|`, hand-placed With-memory
  B, and fixed-margin Placebo C (`C - A2 < 0.15`), with Inconclusive defined as
  every other result. Stage 2 (secondary live monitor, Task 12) runs a 50/50
  holdout recording selection and symmetric `trimmed` status in both arms,
  suppressing Control MCP reads and `write_memory` conflict bodies via
  `tasks.lease_suppress_memories` (surviving lease re-claim after expiry;
  requiring `max_jobs = 1` per machine and `--strict-mcp-config` on Claude Code
  workers), evaluated at fixed checkpoints (`n = 50` safety-only, `n = 100`,
  `n = 300`) with two-look Bonferroni 97.5% CIs.

## Decisions

- **Owner (2026-12-14)**: Keep full scope (all four scopes, three MCP tools,
  local read-only cache, and import) rather than a smaller first version.
- **Owner (2026-12-14)**: Only the owner (under `actors.kind = 'human'`) may
  activate an `authority = 'owner'` memory; any agent, trusted or not, can only
  propose one. This replaces the first draft's proposal.
- **Lead (2026-12-14)**: Extend the same `actors.kind = 'human'` activation
  requirement to `scope = 'user'` memories because they reach every customer's
  work.
- **Lead (2026-12-14)**: A Claude Code worker that receives memories or takes
  part in Stage 2 must run with its own worker token (`can_accept = 0`) and
  without the profile's MCP servers (`--strict-mcp-config`), so it cannot call
  the profile's MCP servers as the lead's actor (`docs/design.md`, "Attempt
  groups").
- **Owner (2026-12-15)**: Keep passwordless SSH to `autobahn-admin` and allow a
  token file, and report every activation with an audit notice. Closing both
  routes was recommended and not chosen. *Reopen condition*: a memory is
  activated that the owner did not approve.
- **Owner (2026-12-15)**: Owner-approved `feedback` rules at `user` scope go to
  headless workers; `mem_type = 'user'` entries do not.
- **Owner (2026-12-15)**: After Stage 1 passes, run the 50/50 live holdout.
- **Owner (2026-12-15)**: `export` includes memories except `user`-scoped ones.
- **Lead (2026-12-15)**: The export needs its own private repository, because it
  holds every customer's content in one tree (`docs/memory.md`, section 11).
- **Lead (2026-12-15)**: The local cache lives under
  `<state_dir>/memory-cache/`, not in Claude Code's auto-memory directory.
- **Lead (2026-12-15)**: The audit notice is listed for 14 days, and no MCP
  tool or command dismisses it. An agent that can change the database directly
  can still remove it.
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
  (Task 8), followed by the Stage 2 live 50/50 holdout (`docs/memory.md`,
  section 9).

## Ruled out

- **Smaller first version (project-only scope, fewer tools, no cache/import)**:
  offered and declined by the owner on 2026-12-14. *Reopen condition*: only if
  owner asks to cut scope after Stage 1 results.
- **Letting a trusted agent set `authority = 'owner'` or activate `scope = 'user'`
  memories**: ruled out by owner and lead on 2026-12-14. *Reopen condition*:
  only by explicit owner decision if interactive CLI approval proves unusable.
- **Treating `can_accept = 0` on a worker's token as a limit on all MCP calls,
  or accepting that a Claude Code worker in the lead's profile can write
  memories as the lead**: ruled out on 2026-12-14 because a Claude Code worker
  inherits the profile's MCP servers (`docs/design.md`, "Attempt groups") and
  could write active memories as the lead or bypass Stage 2
  `lease_suppress_memories`. *Reopen condition*: only if Claude Code workers run
  under dedicated non-lead profiles whose MCP servers already carry `can_accept
  = 0` tokens.
- **Before/after comparison or a 30-task/arm live acceptance trial as the main
  measurement**: before/after is confounded by model and task-mix changes; 30
  tasks/arm has only 12–14% power for a +10 percentage point acceptance lift
  (80% power needs 294–388 tasks/arm). *Reopen condition*: none for 30/arm on
  binary acceptance; Stage 2 reaches 80% power only near 356–470
  tasks/arm at its 97.5% CI.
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

Round-2 design review of commit `32ab709` (18 items, all addressed):
- Worker MCP isolation and `whoami`: stated that `can_accept = 0` binds only
  calls made with the worker's token; required `--strict-mcp-config` (without
  the profile's MCP servers, marking empty-object `--mcp-config` and `${VAR}`
  expansion unverified) for Claude Code workers receiving memories or in Stage
  2; aligned `whoami` and `lease_suppress_memories`; moved accepting lead-profile
  writes to alternatives.
- Threat model and batch approval: limited the Codex sandbox claim to no shell
  network access (`docs/agents.md`, "Codex headless"); required closing both the
  human-token and SSH `autobahn-admin` routes (noting passwordless sudo can mint
  a human token and `ssh-agent` may allow unprompted key use, unverified); added
  an owner question on closing both routes; specified that `memory-approve --batch`
  prints every item, prompts for confirmation, and sends only exact displayed
  `(id, updated_at)` pairs.
- Schema, triggers, and service rules: added `user_id` to
  `memories_active_actor_update` and added `memories_replacement_status_update`
  (9 triggers total); verified all 19 migrations + SQL block + negative cases +
  accept-a-replacement order (activate new row first, then mark old row
  `superseded`) + table-drop rollback in SQLite with `PRAGMA foreign_keys = ON`;
  listed active owner body edits, reviving retracted rows, `DELETE`, and naming
  another human as verifier as service-only; restricted `write_memory(authority:
  "owner")` to `kind = 'human'` and trusted interactive agents (workers and held
  actors refused).
- Delivery, sizes, and style: replaced "always-delivered" with "delivered first,
  up to the cap"; ordered Tier 1 packing and overflow cuts by scope specificity
  then creation order (never `last_verified_at`) and added
  `omitted_owner_rule_ids` / `owner_rules_over_cap`; corrected 40 index entries
  size by measurement (11,121 B compact JSON at 100-byte descriptions, ~278
  B/entry, up to 13,681 B at 160 bytes); corrected `docs/agents.md` gateway
  citation and 8,000-token fraction (1/4 of 32,768; 1/3 of 24,576); removed
  decision history, "Decision 3", "AB-53", "task prompt", and idioms from
  reference prose.
- Implementation task additions (Section 10): same-customer / same-user
  replacement check (Task 2); project-key identifier matching restricted to
  `<KEY>-<N>` or standalone upper-case keys only (Task 2); `max_jobs = 1` per
  machine replacing `concurrency`, expired-lease re-claim keeping
  `lease_suppress_memories`, and omitting `write_memory` conflict bodies while
  suppressed (Tasks 5 & 12); off-by-default `[memory] enabled = false` switch
  until Stage 1 passes (Task 7); verifying Claude Code's disable setting and
  counting past rejected tasks before building the harness, plus noting Stage 1
  does not test selection (Task 8); symmetric `trimmed` exclusion, corrected
  Stage 2 `n = 100` gain (~12–14 pp single-look 95% CI; ~13–16 pp two-look
  Bonferroni 97.5% CI) and fixed checkpoints `n = 50/100/300` (Task 12); capping
  worker proposals in `attention` (Task 5), deleting cached files on revoked
  customer access (Task 10), and migration rollback procedure (Task 1).

## Stage 1 simulation method

Python simulation (`numpy.random.default_rng(20261214)`, 200,000 Monte Carlo
trials per cell, 3 runs per task) evaluating the full Stage 1 recurrence,
noise-floor, and fixed-margin placebo rule (assuming the `<= +15%` cost bar is
met):

- For `rho = 0`: each task's 3-run failure rate in an arm is `Binomial(3, p) / 3`.
- For `rho = 0.5`: each task draws a latent probability `p_i ~ Beta(p * s, (1 - p) * s)`
  with `s = (1 - rho) / rho = 1` (exact marginal probability `p` and exact
  within-task correlation `rho = 0.5`), then draws `Binomial(3, p_i) / 3`.
- Two cross-arm models were run for each `(n, p0, p1)` with `n in {15, 20}` and
  `(p0, p1) in {(0.75, 0.25), (0.50, 0.10)}`:
  1. **Independent-arms Beta-Binomial** (conservative: `A2`, `A3`, `B`, `C`
     draw `p_i` independently; no task-difficulty cancellation across arms):
     - `n = 15, 75% -> 25%`: `rho = 0`: 85.1% pass, 9.2% inconc, 5.7% fail;
       `rho = 0.5`: 71.8% pass, 14.4% inconc, 13.8% fail.
     - `n = 15, 50% -> 10%`: `rho = 0`: 53.4% pass, 37.6% inconc, 9.0% fail;
       `rho = 0.5`: 46.9% pass, 34.1% inconc, 19.1% fail.
     - `n = 20, 75% -> 25%`: `rho = 0`: 88.9% pass, 7.5% inconc, 3.6% fail;
       `rho = 0.5`: 77.1% pass, 12.5% inconc, 10.5% fail.
     - `n = 20, 50% -> 10%`: `rho = 0`: 53.9% pass, 40.0% inconc, 6.2% fail;
       `rho = 0.5`: 49.1% pass, 35.8% inconc, 15.0% fail.
  2. **Paired-baseline sensitivity** (`A2`, `A3`, `C` share each task's
     baseline `p0_i`; `B` draws `p1_i` independently) at `rho = 0.5`:
     - `n = 15, 75% -> 25%`: 80.1% pass, 18.2% inconc, 1.8% fail.
     - `n = 15, 50% -> 10%`: 53.4% pass, 41.9% inconc, 4.6% fail.
     - `n = 20, 75% -> 25%`: 82.9% pass, 16.3% inconc, 0.8% fail.
     - `n = 20, 50% -> 10%`: 53.2% pass, 44.0% inconc, 2.8% fail.
- **Verification of old rule and null false-pass rate** (100,000 trials, same
  seed): under zero placebo effect at `p0 = 0.75, rho = 0`, `P(|C - A2| <= |A2 - A3|)`
  was 57.2% (`n = 15`) and 56.3% (`n = 20`), versus 94.4% / 96.4% for `C - A2 < 0.15`.
  Under a null memory effect (`p0 -> p0`), the full new rule's false-pass rate
  was below 0.5% across all `(n, p0, rho)` cells.

## Left to do

Nothing is planned. Open points outside Tasks 9 to 13 are in the entries for
Memory [3](2026-12-15-memory-conflicts.md),
[4](2026-12-15-memory-mcp-tools.md), [5](2026-12-15-memory-context.md) and
[7](2026-12-16-memory-client-delivery.md).

If Tasks 9 to 13 are reopened (the conditions are in
[the replay entry](2026-12-17-memory-stage1-replay.md)), first check what the
design assumes and the code does not settle: Claude Code's local memory file
format, empty-object `--mcp-config` and `${VAR}` expansion, when `ssh-agent`
prompts, Codex's per-tool approval override, and Antigravity's MCP and skill
config paths.
