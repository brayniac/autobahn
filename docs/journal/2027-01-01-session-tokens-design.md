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
(AB-4964)", and waits for the owner's acceptance.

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
  401 or 403, 10 s limit); AB-5981 checks what the page leaves open.
- The socket refuses a peer whose nearest non-shell ancestor is not an
  agent program (an orphaned MCP server, `mcp-header` in a terminal) and a
  peer under a job's owner or worker process.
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
  (`crates/autobahn-server/src/service/mod.rs:175`).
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
reopen if `headersHelper` cannot be used); a wrapper passing the token
in a variable for a `${VAR}` header (Claude Code reads credential-like
variables as empty in remote headers); proxying the
server's tools through the stdio client (renames every tool); a fixed
lifetime without renewal; self-renewal; `actor-role` on the existing
worker actor (breaks every machine's dispatch at once). Signal-and-restart
is compared in the design and not built: it leaves the long-lived token
in every session.

## Left to do

- Review of round 3, then the owner's answers to the design's five
  questions, asked by the lead with `ask_owner`.
- Tasks AB-5981 (probe `headersHelper`), AB-5982 (server), AB-5983
  (socket), AB-5984 (automatic leads), AB-5985 (dispatch), AB-5986
  (`connect-agent`, docs) and AB-5987 (other agents), filed in `backlog`
  with `needs-owner`. Order: AB-5981 and AB-5982, then AB-5983 (after
  AB-5989), then AB-5985, then AB-5984 and AB-5986.
