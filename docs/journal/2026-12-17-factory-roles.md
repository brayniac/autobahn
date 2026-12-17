---
status: open
opened: 2026-12-17
updated: 2026-12-17
task: AB-1237
branch: task/ab-1237
prs: []
---

# Factory roles: taxonomy, role-attributed accounting, Integrator

Status: outcome open. The design is written ("Factory roles" in
`docs/design.md`); it waits for the owner's answers to its questions. No
implementation task is filed yet.

## Problem

Usage is recorded in `attempts`, `reviews` and `lead_usage`
(`crates/autobahn-server/migrations/0003_training.sql`, `0012`, `0015`,
`0016`), none of which says what kind of work a row was. A sync or repair job
on a task counts as one more attempt by the worker in `model_scorecard`
(`crates/autobahn-server/src/service/scorecard.rs`). A lead's integration work
and its answers to research flags are in `lead_usage` with nothing marking
them. The research tool's judge records seconds per judgement and no tokens
(`judgements.secs`, `crates/researcher/src/db.rs`), and SystemsLab host time
is not recorded in autobahn at all.

## Decisions

- Record a role on each usage row when it is written, not per actor: one lead
  session runs reviewer and integrator subagents. Subagents name their role
  with a `[role:<value>]` prefix on the Agent description, read from the
  `agent-<id>.meta.json` file `subagent_usage` already finds.
- Add a nullable `role` column to the three tables, a new `external_usage`
  table for model and host time outside transcripts, and a `usage_ledger`
  view over all four. No `CHECK` on `role`, so adding a role needs no table
  rebuild.
- Backfill only what a stored field proves (`prompt_template =
  'autobahn-experiment'`, the `research-flag` and `maintain-sweep` labels).
  Everything else reads as its table's default, and the migration date marks
  the start of clean role data.
- Separate a task kind from an execution unit by three rules: an own
  deliverable, started by a schedule or outside event, or acceptable on its
  own. Review, sync, CI watch, merge, planner edits and blind reads are units
  on the task they serve.
- The Integrator goes first, as a lead subagent (needs no new permission),
  then headless once AB-87 gives it a narrower profile. The ordering is not
  measured: integration spend is not separable in today's data, which is what
  stage A is for.
- Kind labels are appended to `KIND_LABELS`, so no existing task changes kind.

## Ruled out

- One ledger table replacing `attempts`, `reviews` and `lead_usage`: every
  reader (scorecard, `task_usage`, `/metrics`, training export) uses columns a
  ledger row would not carry. Reopen if a fourth transcript-shaped source
  appears.
- A role per actor: one actor serves several roles. Reopen if dispatch moves to
  one token per role for permission reasons.
- Inferring the lead main thread's role from its tool calls: which tools ran
  does not say why. Reopen if transcripts gain a per-message tag a session can
  set.
- Heuristic backfill of past sync and merge work: a guess stored as data cannot
  be told from a fact later.
- A deterministic, model-free Integrator: failure classification needs log
  reading. Reopen for the watch-and-merge half if stage A shows most Integrator
  cost is polling.

## Left to do

- Adversarial review of the design section by a fresh reviewer.
- Owner answers to "Questions for the owner" in the section.
- File the nine rollout tasks in "Rollout" after both.
- Unchecked facts the implementation must confirm: which fields SystemsLab's
  experiment API returns (start, end, hosts), and whether rack-ci exposes
  per-run host time.
