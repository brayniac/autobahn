---
status: open
opened: 2026-12-17
updated: 2026-12-21
task: AB-1237
branch: task/ab-1237
prs: []
---

# Factory roles: taxonomy, role-attributed accounting, Integrator

Status: outcome open. The design is written ("Factory roles" in
`docs/design.md`), revised after thirteen adversarial reviews (below), and
revised again in AB-1282 (branch `task/ab-1282`) to the owner's answers of
2026-12-18 ("Owner answers and the AB-1282 revision", below). The rollout
stages are filed as tasks (AB-1284 to AB-1306, "Left to do"); the entry stays
open until they ship.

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
  rebuild. Replaced in AB-1282 by owner answer 1: one `usage_ledger` table
  holds every usage row (below).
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
  Replaced in AB-1282 by owner answer 3: headless from the start, and stage 0
  is not filed (below).
- Kind labels are appended to `KIND_LABELS`. Tasks with one of the existing
  five keep their kind; a task whose only kind label is new changes kind
  (AB-184 goes from `other` to `perf`).
- Integrator stage A has a criterion: combined cost per merged task (every
  `lead_usage` row plus `scope: sync` reviews) and median merge latency,
  each against its spread over the four weeks before. An `integrator` share
  under 10% is a NO-GO for the headless stage B. Replaced in AB-1282: the
  same criterion applies to the headless Integrator, with its attempts added
  to the combined cost; there is no stage B to gate.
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
  Replaced in AB-1282 by owner answer 8: review and complete are authorized
  by role, not by per-actor flags; the reason (a held lease holder may
  complete today) still holds.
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
  appears. Refuted as a reason in AB-1282: the ledger replaces only the usage
  columns; the verdict, claim and group columns those readers use stay on
  `attempts` and `reviews`. The owner chose the ledger (answer 1).
- A role per actor: one actor serves several roles. Reopen if dispatch moves to
  one token per role for permission reasons. Reopened by owner answer 8 in
  AB-1282: a role actor other than `lead` gives its rows its role; the `lead`
  actor still names the role per row, for the reason given here.
- Inferring the lead main thread's role from its tool calls: which tools ran
  does not say why. Reopen if transcripts gain a per-message tag a session can
  set.
- Heuristic backfill of past sync and merge work: a guess stored as data cannot
  be told from a fact later.
- A deterministic, model-free Integrator: failure classification needs log
  reading. Reopen for the watch-and-merge half if stage A shows most Integrator
  cost is polling.
- One token per worker and role (the reopen condition of 98837984's shared
  role token): superseded by job tokens (owner answer B), which also tell two
  jobs of one worker apart. Reopen if minting at dispatch proves
  unreliable and jobs need a token that does not depend on the server at
  dispatch.
- The Planner as a lead subagent with the `planner` token: a subagent uses
  the lead session's MCP servers and token, so its edit would not be
  proposed. Reopen if a subagent can be given its own MCP server and token.
- A server rule accepting a held edit under the caller's own job lease, for
  the Planner: it changes a rule every held actor is subject to. Reopen if
  Planner edits land as notes because of the window between release and
  edit.
- Instead of a marker migration at the end of dual writes: relying on the
  backup alone, or making old binaries check a version row. The first lets
  an old binary start and undercount usage with no error; the second needs a
  change shipped in every older binary. Reopen if `sqlx` changes its default
  for an unknown applied migration.
- Refusing a role worker's other MCP entries by a list of token-bearing shapes:
  the review of 19079c11 found two shapes the list missed (a `sh -c` wrapper, a
  `headersHelper`), after the review of 6e8932fb found an `args` token in the
  matched autobahn-client entry. Other entries are allowed by name per role
  instead. Reopen if listing servers per role proves too restrictive for a
  role's work.
- A holdout of flags that deep reads skip, so the draw could run after deep
  reads: in a count recorded on 2026-12-18 UTC (d3bf0771), 8 of 55 strong flags
  fell in a one-in-four holdout, too few for the draw. Reopen if strong flags
  grow several-fold.
- Echoing `role` and `scope` from `review_attempt` so a client could detect a
  server that dropped them: the wrong row would already be stored and no
  call changes a stored review; `record_review` is refused as unknown
  instead.
- A `method` field in `record_merge`: no KPI read it, and a parent count
  cannot tell squash from rebase.
- Setting `can_review = 0` for every `can_accept = 0` actor in the
  migration: `actor-accept` can set that on any actor, including held
  reviewers. Reopen if the server records which actors `token-create
  --worker` made. Moot after AB-1282: `can_review` is not added; review is
  authorized by role, and actors with no role keep today's rules.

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

## Owner answers and the AB-1282 revision

The owner answered the eleven questions on 2026-12-18. The section's "Owner
answers (2026-12-18)" lists each answer and where the design carries it.
What changed in `docs/design.md`, by answer:

- 1, role storage: "Accounting schema" now has one `usage_ledger` table with a
  `source` column (`attempt`, `review`, `lead`, `external`) instead of role
  columns, a view and an `external_usage` table. Writers write it beside
  their old columns; readers move in three stages; a last migration drops
  `lead_usage` and the usage columns of `attempts` and `reviews`. Kept
  outside, each with a reopen condition: `attempts.duration_ms`,
  `attempt_turns`, and the role, scope and head of attempts and reviews.
- 3, Integrator: headless from the start. "Integrator" states what holds
  before AB-87 (the worker guard covers only the client's tools,
  `review_attempt` refuses only the attempt's own actor, `gh pr merge` is not
  guarded), the limits added without AB-87 (a held `integrator` role that
  cannot review, accept or complete; supervisor-side push; supervisor-side
  merge with its conditions checked in code and through the owner's hook
  script; a remote check after every job), and the prompt rules that remain,
  marked as risks. The job no longer merges: it reports `autobahn-merge`, and
  the supervisor merges on listed repositories (answer 4).
- 7, repeatability: `Significant`, `Indeterminate` and `Valid for` claim forms
  in "Experimenter and Performance Engineer", the Experimenter KPI, and item 7
  of `plugins/autobahn-skills/skills/experiment/references/method-review.md`.
- 8, tokens: "Roles, tokens and permissions" replaces "Permission profiles".
  `actors.role`, a role table in the server's code that authorizes tracker
  actions and is written into the actor's stored flag columns when a role is
  set, and one token per role shared by every worker
  (`[roles.<role>].token_env`); `attempts.worker` already names the worker.
  Refined by answer B (below): a job runs with its own job token.
  The `can_review` and `can_complete` flags of the first design are dropped.
- 10, flag labels: a `flag.` label namespace (not `flag:`, because label names
  cannot contain `:`, `normalize_labels` in
  `crates/autobahn-server/src/service/workstreams.rs`), writable only by the
  `researcher` and `lead` roles and trusted actors with no role, and ignored by
  `OPEN_FLAG` when a label-only edit changes only `flag.` labels. Recommended
  over the exemption by actor. The "Research flags" section's labels are
  renamed to `flag.judged-relevant`, `flag.judged-not-relevant` and
  `flag.agreement-sample`, except in its record of the owner's decision 8
  and its options history.
- 11, merge hook: "The merge hook change" specifies the change to the `cs`
  plugin's `hooks/review_gate.py` and the `review_at_head` read it needs; the
  hook is not changed from this repository.
- 2, 4, 5, 6, 9: as recommended; text updated to cite the answers.
- Review note from PR #232: the deep-read gate opens only on a `done` task or
  `none`, not on `canceled`.
- Review of the revision (a fresh agent on 4ce569f7, verdict "fix first",
  six blocking findings, all taken): the role table is written into the
  stored flag columns, which `OPEN_FLAG`, `select_propose_candidates` and
  `whoami` read directly; tokens are one per role, not per worker and role,
  because only `lead` records reviews and `attempts.worker` names the worker;
  the merge conditions bind the PR to `task/<ref>` and the task's attempts,
  require non-empty CI, and pass a canary through the hook script, which
  exits 0 on bad input; the risk list states that until AB-87 a job can read
  the lead's token and the cs-review records; the draw's `flag.` labelling
  is a lead-run client command with the `researcher` token, and the
  agreement measurement depends on the flag-label stage; open-flag deep reads
  wait for the model measurement; the ledger copies every attempt so the two
  usage backfills are not lost; every migration stage is taken after a
  backup.
- Second review round (a6c12b8b, "fix first", two blocking findings, both
  taken): one actor per role would let a second job of the same role take a
  live lease without a conflict, because `claim_task_with` renews a lease for
  the same actor (`service/tasks.rs`); the lease now records the job's
  session id. The research tool's actor moves to the `researcher` role, which
  `record_external_usage` requires. Also: the merged sha must be the job's
  `base_commit`; task 7 and task 9 in "Research flags" name the role token
  and the flag-label step.
- Third round (6cda64be, one blocking finding, taken): the session rule
  refused a lead's `pickup` from a new session, because `pickup` sends the
  Claude session id (`crates/autobahn-client/src/lib.rs`); the refusal now
  applies only when the live lease's session id is a job id. `write_handoff`
  and `record_attempt` join the session-checked calls.
- Fourth round (897f34c9): no blocking finding. Its one note, what a call
  with no session id means against a job's lease, was taken as a wording
  change in the next commit, which was not reviewed again.
- Rollout: stage 0 is not filed, because the owner's answer 3 decided what it
  was to decide. The stages are renumbered 1 to 18 in filing order; the
  Integrator (stage 8) follows the ledger reader stages so its measurement
  leaves `integrator` attempts out of the worker figures.

### Lead review of 98837984 and answers A and B

The lead's fresh-agent review of 98837984 found fourteen items, and the owner
answered two more questions on 2026-12-18 (UTC, as every date here):
supervisor-side merge through the `cs` hook script with the canary
(approved, answer A), and per-job tokens (answer B). What changed:

- Tokens (answer B; items 3, 8, 11): each role has a long-lived role token,
  and each dispatched job gets a job token minted at dispatch
  (`mint_job_token`, `tokens.job_id`, `task_id`, `expires_at`), bound to its
  role and task. Every call naming another task is refused to it, so one job
  of a role cannot release, hand off, edit or record an attempt on another
  job's task. Before this, `release_task` (`mine`), `write_handoff` and
  `last_claimant_without_successor` (`service/handoffs.rs`) and
  `foreign_lease` (`service/tasks.rs`) compared actors only, and job ids are
  readable from task history. `lease_session_id` is set from the job token;
  `release_task` and `write_handoff` with no session id are refused against a
  job lease. Memory suppression (`suppressed`, `service/memories.rs`;
  `memories_stay_suppressed`, `service/tasks.rs`) is keyed by job for a job
  token, because with one actor per role one job's suppression would hide
  memories from the role's other jobs. The lead keeps long-lived `lead`
  tokens, moved to the role as a deploy step of stage 1; the researcher
  keeps one long-lived `researcher` token, since it takes no lease. A role
  token of a claiming role may only mint. Corrected: today's supervisor
  already treats another job's claim or renewal as a lost lease, keyed by job
  id (`lease_check_on`, `crates/autobahn-client/src/supervisor.rs`); only
  the periodic renewal compares `lease_holder` alone.
- Planner (item 2): a held actor's text or label edit is refused while any
  live lease exists, its own included (`update_task`). The Planner job writes
  `.autobahn-plan.json`; the supervisor releases the lease and then applies
  the edit with the job token, which proposes the task. A lead subagent was
  rejected because it would use the lead's token, so its edit would not be
  proposed.
- Experiment claim forms (item 1): `TPL_EXPERIMENT`
  (`crates/autobahn-client/src/dispatch.rs`) and the experiment skill's
  deliverable now state the three forms; the test
  `an_experiment_task_gets_the_experiment_prompt` checks them.
- Ledger (items 4, 9): stage 10 ships an empty marker migration, because
  `sqlx::migrate!` starts against a database whose applied migrations it all
  knows, so without it an older binary would start and undercount usage.
  `set_attempt_model` (`service/training.rs`) is a writer. `model` holds the
  model id on every row that has one; `resource` holds the host class on `host`
  rows only.
- Flag labels (items 6, 13): the server refuses a `flag.` label on a task
  without `research-flag`; on `research-flag` tasks the `researcher` role may
  change `priority` on any not done or canceled (the research tool raises it,
  `crates/researcher/src/post.rs`) and `flag.` labels only on open flags;
  `flag-label` checks its refs. The research tool's actor moves to `researcher`
  as a deploy step of stage 12, so `[roles.researcher].token_env` holds its
  token from the first stage that uses the role.
- Integrator (items 7, 12): the merge settings in client.toml and the hook
  script are in the risk list, and answer 4 holds for a job that follows its
  prompt until AB-87. The after-job check compares the remote branch with a
  `git ls-remote` read at dispatch, not with `base_commit`.
- Stage 6 depends on 2, 3 and 7 (item 10); dates are UTC (item 14).
- Review of 7b4d86ef (a fresh agent, "fix first", five blocking findings, all
  taken). Recovery, pending releases and pending attempt uploads resolve the
  worker's own token (`recover_dead_jobs_with_tokens`,
  `crates/autobahn-client/src/dispatch.rs`, and `complete_pending_release`,
  `supervisor.rs`), so the supervisor keeps the job's tokens in the job's
  control directory and the client re-mints with the role token when they have
  expired. A fixed expiry from mint time would lapse while a job waits in its
  worker's queue, so the expiry slides with the lease. `release_task` has no
  `agent` argument (`ReleaseArgs`, `crates/autobahn-server/src/mcp.rs`), so its
  session id is its `job` argument. A successful job releases to `review`
  (`success_state`), where a held edit is refused, so a Planner job releases to
  the state it was dispatched from. The `researcher` role may change `priority`
  on any `research-flag` task not done or canceled, because the research tool
  raises it on unproposed backlog flags (`raise`,
  `crates/researcher/src/post.rs`). Also taken: separate supervisor and worker
  tokens, so a worker cannot revoke its supervisor's; `write_memory` and the
  `job` and session id arguments bound to the token; the ledger copies
  `reviews.model`; a `github` host class; the `sqlx` claim cites
  `ignore_missing`; stage 7 merges before stage 6; the no-role refusal of a
  named role moves to stage 2; corrected code locations.
- Review of 3bf77af1 (a fresh agent, "fix first", two blocking findings,
  both taken). A worker's MCP servers take their token from the agent's own
  MCP configuration (`docs/agents.md`), and the supervisor passes only
  `BASE_ENV` and listed names (`dispatch.rs`), so a token in the environment
  would be ignored: dispatch writes a per-job MCP configuration for a Claude
  Code worker (`--strict-mcp-config --mcp-config`) and refuses a role for
  other worker kinds until their per-run options are checked. Stage 12 had
  kept the proposed-only limit on `priority`. Also taken: both tokens expire
  with the job's lease (dispatch claims 60 minutes), the client re-mints on
  any unauthorized reply and the supervisor revokes only when nothing is
  pending, worker tokens are refused `claim_task` and `record_attempt`,
  `log_progress` takes no session id, `write_memory`'s `source_ref` is
  bound, group dispatch takes no role in stage 1, role jobs are drained
  before a rollback of stage 1.
- Review of 49d86b38 (a fresh agent, "fix first", four blocking findings,
  all taken). A token minted with no live lease (before the claim, or after
  the sweeper cleared it) would have expired at once, so minting sets the
  later of 30 minutes and the job's lease. `check_worker_mcp_isolation`
  (`crates/autobahn-client/src/memory.rs`) accepts only one autobahn HTTP
  server with the configured worker's token, and `--strict-mcp-config`
  drops the profile's other servers (SystemsLab for `worktree_lab`), so a
  role worker must already be configured with `--strict-mcp-config
  --mcp-config <file>` naming every server it needs; dispatch copies that
  file with the job's worker token and runs the isolation check on the
  rewritten command. AB-1284 and AB-1295 still described the earlier design
  and are refreshed. Also taken: a re-mint replaces only the supervisor
  token, an unauthorized reply triggers the re-mint on every stored-token
  call, `whoami` returns the job, the per-job files stay outside the
  worktree, and the risk list names the supervisor token a worker can read
  through `AUTOBAHN_STATE_DIR`.
- Review of cd71e5df (a fresh agent, "fix first", three blocking findings,
  all taken). The bullet above said AB-1284 was refreshed before it was; it
  was updated after this review. Dispatch now finds the autobahn entries in
  a worker's MCP file by URL (`<server>/mcp`) and by the `autobahn-client`
  command, as `check_worker_mcp_isolation` matches by URL, and refuses a
  role when another entry carries a tracker token, the file is inline,
  relative or several, or the worker's `env` passes a tracker token; a
  renamed entry would otherwise have kept the lead's token. Also taken: a
  role worker whose file names autobahn-client gets no shared memories (the
  isolation check accepts the HTTP server alone), with a reopen condition;
  `service install` captures the role token variables
  (`crates/autobahn-client/src/service.rs`), so a service-run client can
  re-mint; dispatch revokes the tokens after a failed claim.
- Review of 6e8932fb (a fresh agent, "fix first", one blocking finding,
  taken). autobahn-client takes `--token` ahead of `AUTOBAHN_TOKEN`
  (`crates/autobahn-client/src/main.rs`), so an `args` token in the matched
  entry survived the rewrite. The two autobahn entries are now checked
  against an allowlist (`--agent` only in `args`, `AUTOBAHN_TOKEN` and
  `AUTOBAHN_URL` only in `env`, no `${`, no `headersHelper`), another entry
  naming `autobahn-client` or the autobahn URL is refused, and a worker
  `env` naming a worker's `token_env` is refused. Also: `Authorization` is
  replaced in any case, the host rule compares scheme, host and port, and
  stage 1 lists a test for each refusal shape.
- Review of 19079c11 (a fresh agent, "fix first", two blocking findings,
  taken). A refusal list for other entries missed a `sh -c` wrapper running
  autobahn-client with `--token`, and a `headersHelper` on an entry that
  reaches the server by another address. Other entries are now copied only
  when the role lists them in `[roles.<role>].mcp_servers`, keep substring
  checks for `autobahn-client`, `AUTOBAHN_TOKEN` and `--token`, and no entry
  may have a `headersHelper` or `${`. A wrapper that reads a token from its
  own files cannot be seen from the configuration; it is in the risk list
  under "What holds before AB-87". Also: `AUTOBAHN_URL` must equal the
  server, and an entry with no `type` counts as stdio.
- Review of 95fa5b54 (a fresh agent, "fix first", one blocking finding,
  taken): the substring check read `env` values and not keys, so a listed
  entry with an `AUTOBAHN_TOKEN` key whose command is a renamed
  autobahn-client passed. Keys are checked, and `${` in `command` is
  refused. Also: dispatch refuses a copy containing the value of any tracker
  token the client holds; the role key is `extra_mcp_servers`, distinct from
  `autobahn_mcp_servers` (`crates/autobahn-client/src/config.rs`), and the
  owner writes it; stage 1's deploy step reconfigures the workers that will
  run roles, since today's workers load their profile's servers.
- Review of e89442b0 (a fresh agent, "fix first", one blocking finding,
  taken): the owner's Claude Code workers run a wrapper script that sets the
  subscription's OAuth token from a file and the background-wait ceiling,
  and the design refuses any program but `claude`, while a worker's `env`
  list only passes names through from the client. Stage 1 adds worker keys
  `set_env` and `set_env_from_file`, applied by the supervisor at spawn.
  Also: the token-value check skips unset variables, refuses held values
  under 16 bytes, and includes a client token given with `--token`.
- Review of e60cd68e (a fresh agent, "fix first", two blocking findings,
  taken): the token-value check covered only the MCP copy, not the new keys'
  values, and the files were read at spawn, after the claim; dispatch now
  reads them before the claim, as it reads `[gateway].token_file`, and
  checks their values. The keys also bypassed the billing guard
  (`is_billing_var`, `crates/autobahn-client/src/config.rs`), which now
  applies to them. Also: no name may start with `AUTOBAHN_` or appear in two
  of the three keys, and neither key is written to `spec.json`.
- Review of fa1fbe79 (a fresh agent, "fix first", one blocking finding,
  taken): the design did not say where the new values sit in the worker's
  environment, and the spawn keeps the last value of a duplicate name; they
  now go directly after the `env` pass-through, before the git isolation and
  job variables, and `GIT_CONFIG_` names are refused. Also: the billing rule
  runs in `WorkerConfig::check`, a group- or world-readable client.toml with
  `set_env` is refused, and the values live only in the supervisor's
  payload, memory and the worker's environment.
- Review of 95675e75 (a fresh agent, "merge", three non-blocking findings,
  all taken): the stage 1 test for `GIT_CONFIG_COUNT` could only pass
  through the load refusal, so it now builds the environment without the
  load check; the prefix rule names `WorkerConfig::check`; `GIT_DIR`,
  `GIT_COMMON_DIR`, `GIT_WORK_TREE` and `GIT_INDEX_FILE` are refused; and
  checks that read the worker's profile resolve it from the worker's
  environment, because a `set_env` `CLAUDE_CONFIG_DIR` or `HOME` can differ
  from the client's.
- Review of 38a35ec7 (a fresh agent, "fix first", one blocking finding,
  taken): only `GIT_DIR` makes the `includeIf` entries
  (`crates/autobahn-client/src/shared_state.rs`) miss; the reviewer ran each
  name against git 2.54.0. `GIT_COMMON_DIR`, `GIT_WORK_TREE` and
  `GIT_INDEX_FILE` stay refused because they point git at refs, objects, a
  checkout or an index other than the job worktree's. Also: the refused
  names are refused in `env` as well as the two new keys, and the profile
  rule names `jobfiles::profile_dir`, which treats an empty
  `CLAUDE_CONFIG_DIR` as unset.
- Review of 17fdf278 (a fresh agent, "merge", two non-blocking findings,
  taken): the design now says the name refusal in `env` applies to workers
  with no role, so stage 1's CHANGELOG entry must say so (no `env` list in
  the repository names a refused variable), and the stage 1 tests cover each
  refused name in each of the three keys.

## Left to do

- Stage 1 was split on 2026-12-21: its server half is AB-2239
  (`2026-12-21-role-and-job-tokens.md`), and AB-1284 its client half
  (`2026-12-21-role-dispatch-client.md`). Both are built. Configuring the
  workers and roles and moving the lead tokens to `lead` follow the deploy.
- Build the rollout stages, filed on 2026-12-18 UTC as AB tasks in order: stage
  1 AB-1284, 2 AB-1285, 3 AB-1286, 4 AB-1287, 5 AB-1288, 6 AB-1289, 7
  AB-1290, 8 AB-1291, 9 AB-1292 (in the `cs` plugin's repository), 10
  AB-1293, 11 AB-1294, 12 AB-1295, 13 AB-1296, 14 AB-1297, 15 AB-1298, 16
  AB-1299, 17 AB-1300, and stage 18 one per role: AB-1301 (Planner), AB-1302
  (Release Operator), AB-1303 (Auditor), AB-1304 (Blind Reader), AB-1305
  (Performance Engineer), AB-1306 (Security Auditor).
- AB-547 and AB-548 (Research flags 6 and 7) still name the unprefixed
  labels; stage 12 (AB-1295) updates them, and AB-548's draw waits for it.
- Unchecked facts the implementation must confirm: which fields SystemsLab's
  experiment API returns (start, end, hosts); whether rack-ci exposes
  per-run host time; whether a dispatched Claude Code worker loads the
  owner's plugins and their hooks; and whether repositories other
  than this one have branch protection or rulesets that change the
  Integrator's merge-after-base-moved rule; whether a rack-ci rerun posts a
  new commit status for the same sha and context; and whether a fine-grained
  GitHub token with Pull requests: write and no Contents: write can run `gh pr
  create` and is refused a merge, and which workflows' `GITHUB_TOKEN` can
  write on each repository on the merge list.
