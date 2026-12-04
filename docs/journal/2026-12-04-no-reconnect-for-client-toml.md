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

- MCP has no notification that replaces `InitializeResult.instructions`
  (rmcp 3.11.0, `src/model.rs`, lists the notification methods; its latest
  protocol version is 2026-07-28). So live data moved to `list_workers`.
- No "workers at start" line: it is wrong after the first edit and
  `list_workers` returns the same facts.
- No tool description embeds config, so `tools/list_changed` is not sent.
- `token_env` stays an environment variable and is the one case that needs a
  restart. A `token_file` key adds a second source and a permission check;
  the inline `token` already reloads. Reopen if the owner wants
  token rotation without editing client.toml.
- A running job keeps the URL in its `spec.json`. Pending attempt and release
  files for another URL are left until the client uses that URL again.
- Values read once at start and left that way: the client's environment
  (including the values behind `token_env` and `env`), `--agent`, `--repo`,
  `--machine`, `--state-dir`, and the start-up resume of checkpoint records.
  `gc.*` was already read at each sweep.
