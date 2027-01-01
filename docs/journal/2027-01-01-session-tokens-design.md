---
status: open
opened: 2027-01-01
updated: 2027-01-01
task: AB-4964
branch: task/ab-4964
prs: []
---
# Session tokens: a short-lived token per agent session (design)

## Goal

Keep the machine's long-lived tracker tokens out of every agent session's
environment and MCP configuration, so a session or subagent that prints
its environment exposes only a token that expires with the session, and
so a rotation ends no running session or job. Requested by the owner
after the AB-3967 rotation (AB-3967, progress notes of 2026-12-30 and
2026-12-31).

Outcome open: the design is in `docs/design.md`, "Session tokens
(AB-4964)". It passed review, and the owner chose to run AB-5981 first and
to decide on the rest with its result (AB-4964#q2, 2027-01-01). AB-5981
has run on Linux ([its entry](2027-01-01-headers-helper-probe.md)):
`headersHelper` can be used at user scope; at session start a rejected
header is retried for about 10 s and a failed helper is not, and after a
401 a failed or rejected helper run leaves the server disconnected until
`/mcp`; the `${VAR}` fallback works. Section 3 is updated with it: it has
`mcp-header` always print a header, and gives the options for an
automatic lead, which nobody reconnects by hand, in question 1. The macOS
run is open.

## What the design says

- A session token per agent session, minted from the actor's long-lived
  token, which stays only in the service's env file. Its life follows the
  session's process: the service renews it every 10 minutes (expiry
  2 hours) and revokes it when the process ends. Not tied to the lead
  lease.
- Tokens record their parent; a child survives a plain revoke (rotation)
  and dies with `token-revoke --with-children` (compromise).
- Automatic leads get the token in a 0600 file named by
  `AUTOBAHN_TOKEN_FILE`, with every long-lived token variable removed from
  the pane's and the tmux server's environment. Attended Claude Code
  sessions get theirs over a Unix socket of the service, keyed by the
  agent process; the HTTP entry uses `headersHelper`, whose behaviour is
  taken from Claude Code's MCP page (re-run on each connection and after a
  401 or 403, 10 s limit); AB-5981 checks what the page leaves open. If the
  helper cannot be used, the fallback is a wrapper that starts `claude`
  with a session token in a variable for a `${VAR}` header: the page lists
  the names that read as empty and expands any other.
- For a session, job or worker token the socket refuses a peer whose
  nearest non-shell ancestor is not an agent program (an orphaned MCP
  server, `mcp-header` in a terminal) and a peer under a job's supervisor,
  recovery or worker process. A role token also goes to a job's live
  supervisor or recovery, which is detached and has no agent ancestor
  (`crates/autobahn-client/src/supervisor.rs`, module comment). `status`
  returns no token and answers any peer of the user.
- A repeated socket request renews the stored token before returning it, or
  mints a new one if it was revoked, so a session's single retry after a
  401 does not get the refused token again. The service's first pass after
  a start renews every stored token, so a rotation waits about a minute.
- A session token is a row with `session_id` set, not a new `kind`, whose
  CHECK allows only `'answer'`
  (`crates/autobahn-server/migrations/0029_owner_questions.sql`). Renew and
  revoke name the token's id, so the service never renews a token it did
  not mint.
- Every use of a worker or role token (dispatch, attempt groups, the
  finder's recovery, kept releases, pending attempts, re-mints) takes it
  from the service; a client without one leaves the job to the service.
  Claude Code workers move to role `worker` under a new actor.
- Migration reconnects profiles (`connect-agent --session-tokens`, which
  does not revoke the old token, since profiles and the service can share
  one) before relying on automatic leads' token files, because
  `AUTOBAHN_TOKEN` from `.claude.json` comes first in the token order.
- Rollback of the server needs the SQL the CHANGELOG gives for earlier
  migrations: an older server refuses to start on an unknown migration
  (`crates/autobahn-server/src/service/mod.rs:175`). The SQL deletes the
  session tokens, which the older server would accept as full ones.
- A compromised token has its own steps: rotation steps 1 to 3, then
  `token-revoke --with-children` at once.
- Session tokens cannot mint, renew or revoke tokens.
- Codex, pi and Antigravity are later.

## What job tokens do today when their parent is revoked

Read from the code: job tokens have no parent column
(`crates/autobahn-server/migrations/0027_role_and_job_tokens.sql`), revoke
touches one row (`crates/autobahn-server/src/service/auth.rs`,
`revoke_token_by_id`), `authenticate` checks only the presented row, and
`extend_job_tokens` (`crates/autobahn-server/src/service/tasks.rs`) keeps
extending them with the lease; only a change of role
(`set_actor_role`) cascades. So they survive a role token's revoke, and a
re-mint with the revoked token fails.

## Ruled out

In the design's "Ruled out": a lifetime tied to the lead lease (attended
sessions hold none, and it would let a printed token be kept alive;
reopen if process liveness is unavailable on a platform); children dying
with the parent by default (reopen if compromise becomes the common
reason to revoke); a local HTTP proxy (it needs a static secret again;
reopen if neither `headersHelper` nor the wrapper can be used); proxying
the server's tools through the stdio client (renames every tool); a fixed
lifetime without renewal; self-renewal; renewing by session id (it could
renew a token someone else minted for the session); `kind = 'session'`
(needs a rebuild of `tokens`; reopen if it is rebuilt for another reason);
`actor-role` on the existing worker actor (breaks every machine's dispatch
at once). Signal-and-restart
is compared in the design and not built: it leaves the long-lived token
in every session.

## Left to do

- AB-5981's macOS run, and the owner's decision on the design with
  AB-5981's result, and after that the design's questions 2 to 5, asked
  by the lead with `ask_owner`.
- Tasks AB-5982 (server), AB-5983 (socket), AB-5984 (automatic leads),
  AB-5985 (dispatch), AB-5986 (`connect-agent`, docs) and AB-5987 (other
  agents) wait in `backlog` for that decision. Order: AB-5982, then AB-5983
  (after AB-5989), then AB-5985, then AB-5984 and AB-5986.
