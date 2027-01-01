---
status: shipped
opened: 2027-01-01
updated: 2027-01-01
task: AB-4965
branch: task/ab-4965
prs: []
---
# Finishing a token rotation: `token-revoke --when-idle` and `token-list --holders`

## Goal

A rotation mints new tokens, installs them and restarts the client service;
the old token must stay valid until every lead session and job started
before the restart has ended, since each holds the old value in its process
environment. On 2026-12-30, after the AB-3967 rotation, 16 lead sessions
still held the old lead token, and the only signal was `token-list`'s
`last used`, which lags by up to a minute (`LAST_USED_INTERVAL_MS`,
`crates/autobahn-server/src/service/auth.rs`; see
[the SQLITE_BUSY entry](2026-12-02-sqlite-busy.md)). The owner asked for a
way to finish a rotation without watching (AB-4965).

## What shipped

- `token-revoke --when-idle[=<duration>]` (`Service::revoke_token_when_idle`,
  `crates/autobahn-server/src/service/token_holders.rs`; CLI in
  `crates/autobahn-server/src/main.rs`). With `--id`, `--label` or the token.
  In one `BEGIN IMMEDIATE` transaction it reads the unrevoked token, and
  revokes it only if its `last_used_at`, or `created_at` if never used, is
  at least the duration old. Otherwise it prints when it was last used and
  the token's `--holders` lines (none for an expired token, which the report
  leaves out), and exits 3. 0 is revoked, 1 any error. The
  default is 30 minutes; under 5 minutes is refused, since `last_used_at`
  can be a minute behind.
- `token-list --holders [--user] [--id]`: each active token's last use, idle
  time, and the leases it holds: `lead KEY[/scope]`, `job KEY-N` (a task
  lease whose session is a job id) or `task KEY-N`, with the session or job
  id, when this token last renewed the lease and when it expires; `none`
  when no lease holds it.
- Migration 0038 (`crates/autobahn-server/migrations/0038_token_leases.sql`)
  adds `token_leases`: one row per token and lease holder with the last time
  that token set or extended the lease. It is written in the same
  transaction as the lease: `claim_task`, `log_progress` and `write_handoff`
  (`note_task_lease`, in `service/tasks.rs` and `service/handoffs.rs`),
  `claim_lead`, `renew_lead` and `record_lead_usage`'s renewal
  (`note_lead_lease`, in `service/leads.rs`). A launch reservation is not
  recorded: it is the launching client's call, not the session's.
- docs/agents.md "Tokens" describes both commands, the default, and
  rotation end to end ("Rotating a token").

## Decisions

- A flag on `token-revoke`, not a new subcommand: it takes the same three
  ways of naming a token, and the design's `--with-children`
  (docs/design.md "Session tokens (AB-4964)", section 2) is planned as a
  flag of the same command. `--holders` is a flag of `token-list` for the
  same reason as the planned `--children ID` and `parent` column; it is a
  separate output format, so the plain listing's columns stay as they are.
- The holder is recorded where a lease is written, not on every request.
  The lease is the only place a request names a session or a job; a
  request with no lease (an attended session that claims no lead lease, a
  subagent, a script) carries nothing the server can name, so the report
  shows it as `none` with its idle time. A per-request write would also
  bring back the write the 60 s `last_used_at` throttle removed.
- A separate table, not a `token_id` column on `lead_leases` and `tasks`:
  an automatic lead renews its lease with two tokens when its profile's
  `autobahn` and `autobahn-client` servers have different ones (the HTTP
  server's calls and the client's `record_lead_usage`), and a column would
  keep only the last. The test
  `a_lead_session_holds_the_tokens_that_renew_its_lease`
  (`crates/autobahn-server/tests/lead_leases.rs`) shows both.
- A lease counts for a token only if that token renewed it within 30
  minutes (`HOLDER_WINDOW_MS`). Both renewers run every 10 minutes
  (`LEAD_USAGE_INTERVAL`, `crates/autobahn-client/src/lead_usage.rs`;
  `RENEW_EVERY`, `crates/autobahn-client/src/dispatch.rs`), so a session
  on the token renews within it, and a session resumed in a new process
  under the same id with the new token drops off the old one.
- The 30-minute default threshold is bounded from the code, not measured
  (no live server was read): a running automatic lead's client calls the
  server every 10 minutes from the session's first `record_lead_usage` on
  (past 2 quiet hours, `LEAD_QUIET_LIMIT`, only `lead_usage_mark`, which
  renews no lease), `wait_job` on a job calls only the client, and a job's
  supervisor renews every 10 minutes;
  with the minute of lag that is about 11 minutes. 30 minutes is also the
  lead lease's length. docs/agents.md gives a `sqlite3 -readonly` loop over
  `token_leases` that measures the gap on a server.
- Rows are pruned when the report or `--when-idle` runs: older than 7 days,
  or of a revoked token. A server where neither runs keeps a row per token
  and job; a job adds one row.

## Ruled out

- The optional `superseded` mark with a server-side revoke once idle. Not
  built: it needs a background pass in the server and a setting, and
  AB-5982 (parents of tokens, not built, waiting on the owner) changes what
  a rotation revokes. `token-revoke --when-idle` in a loop does the same
  from the host. Reopen when AB-5982 is decided, or if the owner wants the
  server to finish rotations unattended.
- Recording the token on each request's events. Events are written only for
  some calls and name no session for most; the lease already names it.
  Reopen if the report must name callers that hold no lease.

## Verification

`cargo test --locked -p autobahn-server --test cli` and `--test
lead_leases` pass (the new tests
`token_revoke_when_idle_refuses_a_token_in_use_and_revokes_an_idle_one`,
`token_list_holders_names_the_lead_sessions_and_jobs_on_a_token` and
`a_lead_session_holds_the_tokens_that_renew_its_lease`; each asserts that no
output contains a token value where it runs the binary). With the
`record_lead_usage` note disabled the last one fails at its second holder
assertion. The rest of the workspace was left to CI.

The review of PR #387 found three errors, fixed before the merge:
`log_progress` by an actor that does not hold the lease recorded its token
as a holder (`note_task_lease` now requires the lease's actor;
`a_job_holds_only_the_token_that_renews_its_lease`), an expired token in use
exited 1 instead of 3, and docs/agents.md sent the owner to
`scripts/connect-agent`, which revokes a profile's previous token at once.
It also found mutations that no test caught: the threshold ignored, and no
record in `log_progress`, `write_handoff` and a repeated `claim_lead`. Each
has a test now.

## Left to do

- A lead whose profile's two servers have different tokens: the HTTP
  server's token is used only by the lead's own calls, which stop while it
  waits on a background agent; 30 minutes can revoke it under a live lead.
  docs/agents.md says to wait for `--holders` to show no lead, or to use a
  threshold above 2 hours 30 minutes.
- A role's token only mints its jobs' tokens, so it looks idle while they
  run. docs/agents.md says to wait for the role's jobs to end.
- AB-5982's `--with-children` and `parent` column, when built, sit beside
  these flags.
