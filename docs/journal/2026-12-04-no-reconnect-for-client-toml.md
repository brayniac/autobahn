---
status: shipped
opened: 2026-12-04
updated: 2026-12-04
task: AB-122
branch: task/ab-122
prs: []
---
# No client.toml change needs a reconnect

## Goal

After editing client.toml the owner should not have to run
`/mcp reconnect autobahn-client`. AB-113 (see
`2026-12-03-client-config-reload.md`) made `dispatch`, `list_workers`,
recovery and resumption re-read the file, and left the server URL and the
MCP instructions fixed at start.

## What landed

- `Dispatcher::server` (`crates/autobahn-client/src/dispatch.rs`) returns
  the `--server`/`AUTOBAHN_URL` value if one was given
  (`Options::server_pinned`), else the current file's `server`, else the
  start-up URL. `dispatch`, recovery and pending-upload and release
  resumption call it. `Mcp::client` (`mcp.rs`) replaces the `Client` (and
  its HTTP connection) for `pickup` and `checkpoint` when the URL differs.
- The instructions are static (`build_instructions` takes no config).
  `list_workers` returns a `WorkerList`: the workers and `dispatch_policy`.
  The "client.toml changed ... reconnect" warning is removed; nothing is
  stale.
- Tests: `a_changed_server_is_used_by_the_next_dispatch`,
  `a_pinned_server_ignores_client_toml`,
  `list_workers_returns_the_current_dispatch_policy`
  (`tests/dispatch.rs`); `the_tools_use_the_current_server`,
  `instructions_hold_no_client_toml_content`,
  `list_workers_returns_workers_and_policy` (`mcp.rs`). Each was run red
  against a mutation: `server()` ignoring the file, `list_workers` dropping
  the policy, a worker line added to the instructions, `Mcp::client` never
  replacing the client.
- `docs/design.md` "Config reload" lists every key and when it takes effect.

## Decisions

- A client reads the instructions when it chooses: in the `initialize`
  result, or from protocol 2026-07-28 in the `server/discover` result
  (`ServerPeerInfo.instructions`, rmcp-3.11.0 `src/model.rs`). No server
  notification asks it to read them again (`ServerNotification`, same file),
  so a change after the client read them would not reach the session. Live
  data moved to `list_workers`.
- No "workers at start" line: it is wrong after the first edit and
  `list_workers` returns the same facts.
- No tool description embeds config, so `tools/list_changed` is not sent.
- `token_env` stays an environment variable. Values read from the client's
  environment, which is fixed at start (a `token_env` variable's value and the
  variables a worker's `env` names), are the case that needs a restart. A
  `token_file` key adds a second source and a permission check; the inline
  `token` already reloads. Reopen if the owner wants token rotation without
  editing client.toml.
- A running job keeps the URL in its `spec.json`. Pending attempt and release
  files for another URL are left until a client starts with that URL.
  Removing `server` returns to the start URL; the last URL used is not
  tracked.
- `pickup` and `checkpoint` keep sending the start-up `AUTOBAHN_TOKEN` after
  a `server` change; tokens are not paired with servers. A `server` edit
  works without a restart only when that token is valid at the new URL.
- Values read once at start and left that way: the client's environment
  (including the values behind `token_env` and `env`), `--agent`, `--repo`,
  `--machine`, `--state-dir`, and the start-up resume of checkpoint records.
  `gc.*` was already read at each sweep.

## Review and mutation checks

A fresh `/cs:review` of 4a0a0cd found the code sound and these gaps, fixed in
the commit that follows it:

- The MCP claim was wrong for protocol 2026-07-28, which delivers the
  instructions in `server/discover`. design.md, the `mcp.rs` comment and the
  Decisions above now say what a client reads and when.
- `dispatch` read client.toml twice (`refresh()`, then `server()`).
  `Dispatcher::server_of(&Config)` takes the URL from the snapshot `dispatch`
  already holds. No test covers the single-read property.
- Removing `server` returns to the start URL; design.md and the code comment
  said it kept the URL in use.
- `pickup` and `checkpoint` keep the start-up token after a `server` change;
  documented in design.md, the key table and the CHANGELOG.
- A checkpoint record is matched only by an equal server URL
  (`crates/autobahn-client/src/lib.rs`, `prior`). A checkpoint interrupted on A
  and retried after an edit to B records a second handoff; the A record stays
  `pushing`.

Mutations, each run with `cargo test -p autobahn-client --test <suite> <name>`
and each turned a test red before the original was restored:

- `server()` ignoring the file: `a_changed_server_is_used_by_the_next_dispatch`.
- `list_workers` dropping `dispatch_policy`:
  `list_workers_returns_the_current_dispatch_policy`.
- A worker line added to the instructions:
  `instructions_hold_no_client_toml_content`.
- `Mcp::client` never replacing the client: `the_tools_use_the_current_server`.
- `find` passing `&self.start_server` to `start_recovery`:
  `recovery_uses_a_server_changed_after_start` (`tests/supervisor.rs`) failed
  after 61 s with the job stuck in `recovering`. The test first used a
  killed supervisor, which passed under the mutation because a recovery
  reads the URL from `spec.json`; the URL passed in matters only for a job in
  `dispatching` with no spec, so the test now stops a dispatch after its claim.

Not covered by a test: `resume_pending_releases` and
`resume_pending_attempts` with the live URL. They run once at client start,
before a later edit can change the file, so a test would have to change the
file between building the dispatcher and the call; the mutation of those two
calls was not shown to fail a test.
