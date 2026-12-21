---
status: shipped
opened: 2026-12-21
updated: 2026-12-21
task: AB-2239
branch: task/ab-2239
prs: [257]
commits: [2f0841cd, ae577492]
---
# Role tokens, job tokens and leases by session: the server's half

## Goal

Stage 1 of the Factory roles rollout (`docs/design.md`, "Rollout") was one
task, AB-1284. It was split: AB-2239 is the server's half, merged and deployed
first, and AB-1284 is the client's half. The rules are the design's
("Tokens and authorization by role"), and the reasons behind them are in
[2026-12-17-factory-roles.md](2026-12-17-factory-roles.md). This entry records
what the server's half built, what the design left open, and what AB-1284
still has to test.

## What changed

In 2f0841cd, with the review's fixes in ae577492; "Roles and job tokens" and
"Task leases" in `docs/design.md` describe the result.

- Migration 0027: `actors.role`; `tokens.job_id`, `task_id`, `job_side` and
  `expires_at`; `tasks.lease_session_id`.
- `service/roles.rs`: the role table. `service/auth.rs`: `create_role_token`,
  `set_actor_role`, `mint_job_token`, `revoke_job_token`, and `authenticate`
  returning the token's job.
- `service/tasks.rs`, `handoffs.rs`, `training.rs` and `memories.rs`: the
  binding of a job token, the session rules, the expiry that moves with the
  lease, and suppression by job.

## Decisions

- `lead` and `researcher` tokens cannot mint. The design says "only a role
  token may call it"; neither role runs dispatched jobs. Reopen if one does.
- A role token revokes only tokens of the same user and role. Two users can
  each have an actor of one role.
- `actor-role ... none` exists, so that a role can be taken off again. It
  leaves the settings the role wrote. A change of role revokes the actor's
  job tokens, because they were minted under the old one.
- `token-create --role` refuses an existing actor without that role, as
  `--held` and `--worker` refuse one with the other setting.
- The limit on a role token (only `whoami`, mint and revoke) is checked where
  requests come in, in `Mcp::call_tool` and the API's middleware, not in each
  service method. `call_tool` runs before the arguments are parsed and has a
  list of the three open tools, so a new tool is refused by default.
- A re-mint returns `worker_token` null and leaves its expiry alone. The
  server has only its hash, and the design has the supervisor's next claim
  move the expiry.
- "Names another job" means a value with a job id's form
  (`autobahn_types::is_job_id`) that is not the token's. An agent's own
  session id is not refused, because agents pass one by habit. The claim,
  the stored handoff and the attempt's event get the token's job id in its
  place: the client finds a job's handoff by that field.
- `mint_job_token` and `revoke_job_token` read the actor's role and the
  calling token again inside their write transaction. The review showed that a
  mint which had authenticated before an `actor-role` committed returned
  tokens for the new role. `authenticate` also refuses a job token whose
  actor's role runs no jobs. The other statements that write tokens or roles
  read what they depend on in the same transaction or statement.
- A group's creator may change the group, so a job token of that actor could
  abandon a group on another task. `may_manage` now checks the token's task
  first. `create_group` and `select_attempt` refuse every held actor, and a
  claim checks that the group is the task's.
- In `record_attempt`, a `lease_renewed` event that names the job counts as
  its claim. A dispatch is recorded that way when a `pickup` by the same actor
  takes the task between dispatch's check for a lease and its claim, and the client reads both kinds as the job's claim (`Who::is_claim`,
  `crates/autobahn-client/src/lease.rs`). Reopen if a renewal can name a job
  that did not make the call.
- `token-list` leaves out expired tokens, but `token-revoke` takes them: the
  job's next claim makes an expired token valid again.
- `record_attempt`'s job check applies to a caller with no job token only
  while that actor holds a job's lease. The design lists it under "Against a
  job lease", and an actor with no role is to behave as today.
- A job token's `log_progress` is refused when the job holds no lease, which
  includes after a release or a sweep. The design refuses it when the job "is
  not the lease's session id". AB-1284 has to write any note before the
  release.
- `actors.role` has no `CHECK`, so a new role needs no table rebuild. A role
  the server does not know refuses the token, so it is not read as no role.
- The table's `flag.` labels column is left to stage 12, which adds the rule
  that reads it.
- No backfill of `lease_session_id`. While a lease live at the upgrade lasts,
  its actor's calls need not name a session; its next claim sets one. After it
  lapses, `write_handoff` compares the last claim event's session id, which
  was recorded before the migration too.

## Compatibility with a client built from main

Read in `crates/autobahn-client/src` at 6e7087ae: which session id each lease
call sends.

- Dispatch's claim and `Secure::claim` send the job id as
  `agent.session_id`, for a single job and for a group's.
- `release_prior`, the release when a supervisor does not start, the release
  of a job canceled while queued and a pending release send it as `job`. The
  normal release sends it as `job` and in the handoff.
- `write_handoff` on a lapsed lease sends it in the handoff's agent, and
  `record_attempt` as `job_id`.
- `pickup` and `checkpoint` send the agent's session id, which does not have
  a job id's form, so their leases are not job leases.
- `log_progress` and `complete_task` have no session rule without a job token.

None of the calls a job's supervisor or dispatch makes omits the job id, so
the rule did not have to be weakened. `job` on `release_task` came with
54a0adc6 (#174, v0.1.28); the CHANGELOG has a note for older clients.

One call by another session is refused later than it should be. `refusal` in
`crates/autobahn-client/src/checkpoints.rs` is `checkpoint`'s check before it
commits, and it compares only the actor. A session that uses the worker's own
actor and checkpoints a task that a job of that worker holds, or held last,
passes it, commits and pushes, and the server then refuses the handoff. The
server's refusal is what the design asks for. AB-1284 adds the comparison of
session ids to the client.

The client's source is unchanged. Five of its supervisor tests changed
(`tests/supervisor.rs`, `tests/supervisor/groups.rs`): each made a raw
`claim_task` or `release_task` with no session id, or another one, against a
running job's lease, and the rule refuses exactly that. Four now clear
`lease_session_id` first, which is the state of a lease taken before the
migration. The fifth, `a_stage1_owners_release_is_found_released`, names the
job in its handoff.

## Ruled out

- Applying `record_attempt`'s job check to every caller: it broke a no-role
  actor recording attempts under several job ids on a task it had claimed
  (tests in `training.rs`, `knowledge_search.rs` and `cli.rs`). Reopen when
  every worker has a role.
- Refusing a job token any `agent.session_id` other than its job's: a worker
  that passes its agent's session id would be refused on calls the design
  allows. Reopen if a job needs its agent's session on the lease.

## Verification

`cargo test --workspace` and `cargo clippy --locked --workspace --all-targets
-- -D warnings` pass on 2f0841cd.

Mutation check: 26 edits, each removing or weakening one guard in
`service/tasks.rs`, `handoffs.rs`, `training.rs`, `memories.rs`, `auth.rs`,
`mcp.rs` or `api.rs`, with `cargo test -p autobahn-server --test roles` run
on each. 25 made a test fail. The one that did not removed the task check in
`complete_task`, which no request reaches today: no role that gets job tokens
may complete, and the role check comes first.

After the review, 21 more edits, run the same way on ae577492. Each made its
own test fail:

- the re-check in mint and revoke, its role half and its token half;
  `authenticate`'s role check;
- the actor and the session in a new token's expiry; a job token row with no
  side, or with no task, accepted, or read as a role token;
- `token-list`'s expiry filter, and `token-revoke --label` limited to it;
- `release_task` and `write_doc` opened to a role token, and one `/api`
  route;
- the task check in `may_manage`; the token's job ending its group slot; the
  job id in a stored handoff; `lease_renewed` as a claim in `record_attempt`;
  `propose-tasks` clearing `lease_session_id`.

## Left to AB-1284

The stage 1 tests of `docs/design.md`, "Rollout", that need the client. The
rest are in `crates/autobahn-server/tests/roles.rs` and `cli.rs`.

- The worker agent's own `whoami` reports the worker token's job id. The
  server's test covers the response for a worker token.
- Dispatch with a role: refused with no token configured, before spawning;
  refused against a server without `mint_job_token`, for a worker kind other
  than Claude Code, and for a group; tokens revoked after a failed claim; the
  pre-spawn `whoami` role check.
- A job queued for more than 30 minutes keeps its tokens by renewing.
- A no-role job canceled while queued releases, from the client's side. The
  server's test covers a release that has only `job`.
- A role job whose supervisor was killed is recovered at the next client
  start. A pending release completes through a re-mint after its token expired
  or was revoked. Recovery with the token files gone re-mints and revokes.
- `set_env` and `set_env_from_file`: each reaches the worker; the refused
  names and the refused `GIT_DIR`; billing names; a name in two keys; a file
  holding a worker's token; a missing file refused before the claim; neither
  key in `spec.json`; a `client.toml` others can read; dispatch's own values
  winning; `HOME` and `CLAUDE_CONFIG_DIR`.
- The per-job MCP file: a renamed autobahn entry rewritten; a lower-case
  `authorization` header replaced, leaving one; every refusal shape in "How
  the worker gets its token"; an empty or short held token value; a file
  holding a configured token's value.
- `service install` writes every `[roles.<role>].token_env`.
- A `tracker`-profile role worker whose MCP file names only the autobahn HTTP
  server gets memories.
- `checkpoint` by a session of the worker's actor, on a task a job holds or
  held last, is refused before it commits ("Compatibility" above). The design
  does not list this one.
- The supervisor's comparison of `lease_session_id` with its job id at
  renewal, and whether profile plugins load MCP servers under
  `--strict-mcp-config`. The design lists both as work, not as tests.
