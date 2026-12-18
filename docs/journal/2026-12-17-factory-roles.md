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
`docs/design.md`) and revised after thirteen adversarial reviews (below); it
waits for the owner's answers to its questions. No implementation task is
filed yet.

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
  'autobahn-experiment'`, the `maintain-sweep` label), and apply the same
  rules at write time so an older client's rows are placed. Everything else
  reads as its table's default, and the migration date marks the start of
  clean role data.
- Add `reviews.scope` (`attempt` or `sync`) and `reviews.head_sha`. A sync
  review must be recorded on an attempt (`record_review`, like
  `review_attempt`, takes an attempt id), and without the scope it would
  flip the scorecard verdict and `review_tier`'s earlier-reject rule. Sync
  and security reviews use the new `record_review` tool, so an older
  client or server cannot drop the scope.
- The Researcher's deep read is a client command with no tools, like the
  flag pass, not a dispatched job: `claim_task` refuses a proposed task
  (`crates/autobahn-server/src/service/tasks.rs`), and a flag is one.
- Separate a task kind from an execution unit by three rules: an own
  deliverable, started by a schedule or outside event, or acceptable on its
  own. Review, sync, CI watch, merge, planner edits and blind reads are units
  on the task they serve.
- The Integrator goes first, as a lead subagent (needs no new permission),
  then headless once AB-87 gives it a narrower profile. The ordering is not
  measured: integration spend is not separable in today's data. Rollout stage
  0 estimates it from existing transcripts before any schema change.
- Kind labels are appended to `KIND_LABELS`. Tasks with one of the existing
  five keep their kind; a task whose only kind label is new changes kind
  (AB-184 goes from `other` to `perf`).
- Integrator stage A has a criterion: combined cost per merged task (every
  `lead_usage` row plus `scope: sync` reviews) and median merge latency,
  each against its spread over the four weeks before. An `integrator` share
  under 10% is a NO-GO for the headless stage B.
- Stage B's job does not push: a GitHub token that can push needs Contents:
  write, which can also push to `main` and merge, and this repository's `main`
  has no protection or ruleset. The supervisor pushes only a fast-forward;
  the job's token has Pull requests: write, and Actions: write only where
  no workflow's `GITHUB_TOKEN` can write. Reopen if a ruleset
  restricting `main` to the owner is put on every repository on the merge
  list.
- A new `can_complete` flag off for the `integrate` actor: a held actor with
  the lease may call `complete_task` (`service/tasks.rs`), which would mark
  a task done with its PR unmerged. Separate from `can_review` because the
  server allows a held lease holder to complete, and a later flow may use it.
- The sync review's tier comes from a lead-side client tool, `sync_tier`, so
  the Integrator cannot lower the tier of its own sync's review.
- Deep reads on open flags wait until the agreement measurement (task 7 of
  "Research flags") ends, because it draws more than once and each draw must
  find no deep-read flag; `[researcher].deep_read_after` names the task.
  Reopen if task 7 is dropped from the plan.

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
- A holdout of flags that deep reads skip, so the draw could run after deep
  reads: on 2026-12-17, 8 of 55 strong flags fell in a one-in-four holdout,
  too few for the draw. Reopen if strong flags grow several-fold.
- Echoing `role` and `scope` from `review_attempt` so a client could detect a
  server that dropped them: the wrong row would already be stored and no
  call changes a stored review; `record_review` is refused as unknown
  instead.
- A `method` field in `record_merge`: no KPI read it, and a parent count
  cannot tell squash from rebase.
- Setting `can_review = 0` for every `can_accept = 0` actor in the
  migration: `actor-accept` can set that on any actor, including held
  reviewers. Reopen if the server records which actors `token-create
  --worker` made.

## Review findings

Twelve reviews, ten by fresh agents and two by the lead (of 779a6062 and
81e095f2), read 66aaef9c, 7e213eba, 99f6a08f, 779a6062, 3d696e67, 4a3a334a,
ad415be5, 46ca7d21, 2a61046e, 81e095f2, cad05fc3 and d6cdc6e1. Each returned
"fix first"; every finding was taken. A thirteenth, a fresh agent on
798d4d67, found no blocking issue; its six wording findings were taken in
93889ee6.
What they changed in the design:

- Deep read: a unit on the flag task run by the client with `no_tools`, not a
  dispatched job (proposed tasks cannot be claimed, and `write_doc` has no
  held check, so `tracker` is not read-only). It skips open
  `agreement-sample` flags, and on open flags it waits until the agreement
  measurement (task 7) ends, so no draw's strong flags are biased toward
  older ones.
- Accounting: an Integrator subagent's spend carries an explicit `task_id`;
  `external_usage` rows that collide in a project merge are summed; sync and
  security reviews go through a new `record_review`, which older clients and
  servers refuse, and every reader of an attempt's verdict filters them.
- Sync review tier: a `git rev-list --first-parent` and `git merge-tree`
  check run by the lead's client (`sync_tier`), not reported by the
  Integrator; `Cargo.lock` with a new version is T2; `review_tier` is not run
  over a sync range.
- Merge record: `record_merge` writes `task_merged`, is idempotent per
  `merged_sha`, needs an accepting review at the PR head, keeps the branch
  when `gh` fails, and skips with a warning when there is no PR.
- Stage B limits, which an earlier revision wrongly said the worker guard
  provided (it covers only autobahn-client's own tools): a GitHub token without
  Contents: write, with the supervisor pushing only a fast-forward of the
  branch; a new `can_review` flag off; a held actor; and a new `can_complete`
  flag off, because a held actor holding the lease may otherwise call
  `complete_task`. The `can_review` migration covers actors in `attempts` only,
  as migration 0014 did, so held reviewers keep it.
- CI parks: a GitHub Actions id is `<run id>/<run attempt>`, a commit status
  park names the context and resumes on its newest status, a job that has
  just synced parks with `new` and the supervisor fills in the pushed sha,
  every park has a deadline, and the supervisor and resume pass read `ci`
  lines from integrator jobs. On rack-ci the job cannot rerun and reports to
  the lead. Every unsuccessful end of an integrator job releases to `review`.
- The release tag is pushed by the lead after the merge, not by the job.
- Security gate: advisory phase holds triggered changes at T2, then blocking.
- Stage A criterion: all `lead_usage` rows plus `scope: sync` reviews, with
  latency judged against its own spread.

## Left to do

- Owner answers to "Questions for the owner" in the section.
- File the rollout stages 0 to 10 in "Rollout" as tasks after the owner
  answers.
- Unchecked facts the implementation must confirm: which fields SystemsLab's
  experiment API returns (start, end, hosts); whether rack-ci exposes
  per-run host time; whether a subagent's own subagents write transcripts
  that `subagent_usage` and `record_lead_usage` find (stage A has the lead
  start the sync reviewer for this reason); and whether repositories other
  than this one have branch protection or rulesets that change the
  Integrator's merge-after-base-moved rule; whether a rack-ci rerun posts a
  new commit status for the same sha and context; and whether a fine-grained
  GitHub token with Pull requests: write and no Contents: write can run `gh pr
  create` and is refused a merge, and which workflows' `GITHUB_TOKEN` can
  write on each repository on the merge list.
