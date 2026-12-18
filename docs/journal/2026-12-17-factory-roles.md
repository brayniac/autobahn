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
`docs/design.md`) and revised after nine adversarial reviews (below); it waits
for the owner's answers to its questions. No implementation task is filed
yet.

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

## Review findings

A fresh reviewer read 66aaef9c and returned "fix first" with 15 findings, and
read the revision 7e213eba and returned "fix first" with 10 more, then 99f6a08f
with 5 more (wording: reviewer profile, the security-review head rule, a NULL
`head_sha`, a mistagged window, where a stage B sync review is recorded). All
were taken; the last five were applied before the fourth review (the lead's,
below). These changed the design:

- The deep read as a dispatched job on a flag could not run (proposed tasks
  cannot be claimed) and its `tracker` profile is not enforced for dispatch;
  `write_doc` has no held check, so the profile is not read-only.
- An Integrator subagent's spend on a task in `review` (no lease) would be
  credited to another task by the lease-interval rule; fixed with an explicit
  `task_id` from the subagent tag.
- `external_usage`'s unique index dropped every project after the first for
  one researcher run, and every rerun on one sha.
- Object-shaped `findings` would break older clients decoding
  `Review.findings`; replaced by a separate `finding_details`.
- The merge gate accepted any review at the head, a reject included; it now
  needs an accept. Four more readers of an attempt's verdict
  (`select_attempt`, the memory-arm report, the web attempt view,
  `autobahn_reviews_total`) must filter sync and security reviews.
- No Claude Code built-in subagent type is read-only, so `read_only` needs a
  custom agent definition.
- Corrected: an earlier revision said stage B cannot record reviews or
  merge because of the worker guard. That was wrong. The guard
  (`refuse_in_worker`, `crates/autobahn-client/src/mcp.rs`) covers only
  autobahn-client's own tools in the worker's process. The server's
  `review_attempt` refuses only the attempt's own actor
  (`crates/autobahn-server/src/service/training.rs`), and `gh pr merge` is
  not guarded; until AB-87 a job has the user's `gh` credentials. Stage B's
  limit is a prompt rule until the `integrate` profile exists, which now
  has to refuse both (a GitHub token that cannot merge, and a new
  `can_review` flag off).

The lead's review of 779a6062 (a fresh agent) returned "fix first" with 11
items. All were taken. Besides the correction above, these changed the
design:

- Project merge would fail on `external_usage`: a researcher run with rows
  in both projects violates the unique index under the plain
  `UPDATE ... SET project_id` that `service/merge.rs` uses for
  `lead_usage`, and the merge rolls back. Colliding rows are now summed
  into the target and the source row deleted, with a stage 1 test.
- `review_tier`'s earlier-reject rule now skips only sync reviews. Skipping
  `security_reviewer` rejects too would have let a doc-only or test-only
  change to a task a security review rejected get T1.
- More verdict readers: `task_usage.accepted`, the `review_templates`
  counts in `project_usage` (now keyed by role and scope too), and the
  `attempt_reviewed` event in `attention` and `catch_up`. The
  `lead-resume` skip of a job with a later job would skip a worker's job
  once an integrator job exists; that change is rollout stage 10.
- The sync review's T1 condition is now a named check (`git merge-tree`
  against each pushed merge), with T2 when it cannot be computed.
- The security gate has two stated phases: advisory, where `review_tier`
  holds every triggered change at T2 so T2's security mandate still
  applies, and blocking.
- Stage A Integrator keeps the session model: it has the lead's
  permissions and reads untrusted CI logs and conflict text.
- The merge step needs the owner's merge-hook record of a `cs:review` of
  the head, besides the autobahn review; replacing it is owner question
  11.
- Stage 5 depends on stage 1. The deep read has a selection rule for when
  the flag pass is a NO-GO (strong flags, capped, plus the agreement
  sample).
- The draw's `agreement-sample` labels move sampled flags out of the flags
  inbox and into `attention`'s `proposed` list, as `judged-*` labels do;
  owner question 10 now covers both and recommends an `OPEN_FLAG` rule.

A fifth review, a fresh agent on 3d696e67, returned "fix first" with 9
findings and nits. All were taken:

- The sync-review T1 check and `record_merge`'s `commits` now walk
  `git rev-list --first-parent`, so the base's own commits brought in by a
  merge are not counted, and `review_tier` is no longer run over the sync
  range: it diffs trees and would classify the base's changes. The security
  flag for the merge gate comes from the accepted attempt's diff.
- Deep reads no longer run on open `agreement-sample` flags: a recommended
  answer on the flag would anchor the lead answers that the flag-pass
  measurement uses as its reference. Deep-read agreement is measured on
  sample flags already answered, with assessments kept in client state.
- The stage A criterion includes `scope: sync` review cost, because those
  reviews move from `lead_usage` to `reviews` in stage A and would lower
  the figure with no change in the work; latency gets its own spread.
- The scorecard leaves out only roles that act on another task's work, so
  `experiment` and the new kind rows keep their attempts.
- Stage B parks release the task to `blocked`, which needs the supervisor
  to read `ci` park lines from integrator jobs
  (`crates/autobahn-client/src/dispatch.rs` reads them only for experiment
  jobs).
- `can_review` is cleared by `record_attempt` as `can_accept` is (see the
  sixth review below for its starting values).
- `task_usage.rounds` and `project_usage`'s worker rows count only
  task-owning attempts; `attempt_reviewed` feeds `catch_up` only.
- Owner question 10(a) exempts label edits only from named actors.

A sixth review, a fresh agent on 4a3a334a, returned "fix first" with 12
findings. All were taken:

- A flag deep-read before the agreement draw would carry a recommendation
  into the sample; the draw now leaves out deep-read flags.
- A CI park after a rerun named the same sha and would be refused by the
  resume pass's re-park check (`crates/autobahn-client/src/experiment.rs`);
  `ci` park lines now name the run id.
- `can_review` would have started at 1 for existing and new worker actors;
  it now starts at 0 for every actor in `attempts` and for
  `token-create --worker`, as migration 0014 does for `can_accept`, and
  the pre-spawn `whoami` check refuses a worker with it on.
- Older clients and servers drop unknown review fields with no error, so
  `review_attempt` echoes `role`, `scope` and `head_sha` and the skills
  check them.
- The stage A cost figure now reads all `lead_usage` rows, because stage 1
  moves tagged subagent windows out of `lead`, and latency starts at the
  earliest functional accept.
- `record_merge` is idempotent per `merged_sha`, checks the head as step 7
  defines it, and records `commits` as NULL when the accepted commit is not
  an ancestor of the PR head.
- Owner question 11(b) no longer leans on `can_review`, which removes worker
  actors only.
- Smaller fixes: where a sync review is recorded in each stage, one
  exclusion list for the role filters, three limits for the `integrate`
  profile, a held actor's state changes refused rather than proposed,
  `[resume.projects]` for stage B, and `Cargo.lock` counted as mechanical
  only when it resolves no new version.

A seventh review, a fresh agent on ad415be5, returned "fix first" with 10
findings. All were taken:

- A GitHub Actions rerun keeps its run id, so a `ci` park id is
  `<run id>/<run attempt>`; whether rack-ci posts a new status on a rerun
  is unchecked.
- Echoing `role` and `scope` from `review_attempt` would catch a dropped
  field only after the wrong row was stored, and no code path changes a
  stored review. Sync and security reviews now go through a new tool,
  `record_review`, which an older client or server refuses as unknown.
- `Cargo.lock` with a new version is now T2 in step 4's check and in the
  unassisted KPI, not only in step 2.
- `record_merge`: one path rule per kind of merge, fields that
  `gh pr view` returns (`headRefOid`; `method` from the parent count), the
  newest review at the head must accept, and no merged PR means no record.
- `can_review`'s migration is in stage 8 and also covers worker tokens
  that have recorded no attempt (`can_accept = 0`).
- A held actor's edits on a task in `review`, `blocked` or leased are
  refused, not proposed.
- The draw also leaves out flags with a deep-read note, and names how it
  reads both.

An eighth review, a fresh agent on 46ca7d21, returned "fix first" with 9
findings. All were taken: the security gate's mechanical-files rule now
also excludes a `Cargo.lock` with a new version; `record_merge` drops
`method` (no KPI read it, and a parent count cannot tell squash from
rebase) and keeps the branch and returns an error when `gh` fails, so a
retry can record the merge; the stage B resume waits on each parked run
(GitHub Actions run attempts are check runs, not the combined status);
and the remaining references to `review_attempt` for sync and security
reviews, the `integrate` refusal and owner question 11 name
`record_review`.

A ninth review, a fresh agent on 2a61046e, found three issues, all taken:
`complete` returned an error for a task with no PR or a remote not on
GitHub, which a retry could not clear (those now skip with a warning); a
commit status cannot change, so a park on a status id would never resume
(a park now names the status context and resumes on the newest status for
it); and the decision above still named `review_attempt` for sync reviews.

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
  Integrator's merge-after-base-moved rule.
