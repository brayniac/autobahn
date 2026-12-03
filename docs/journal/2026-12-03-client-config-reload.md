---
status: shipped
opened: 2026-12-03
updated: 2026-12-03
task: AB-113
branch: task/ab-113
prs: []
---
# dispatch and list_workers read the current client.toml

## Goal

A long-lived `autobahn-client` read client.toml once, at start. After a worker's
`model` changed, clients started earlier kept dispatching with the old model id
and recorded attempts under it. The engine behind the worker answered any model
id, so nothing failed.

## What landed

- `Dispatcher::refresh` (`crates/autobahn-client/src/dispatch.rs`) re-reads the
  file; `dispatch` and `current_workers` (used by `list_workers`) call it. A
  parse failure keeps the last good config and returns a warning. A file whose
  text differs from the start-up text returns the stale-instructions warning.
- `main.rs` passes the config path in `Options::config_path`.
- `list_workers` returns `warnings`; `dispatch` adds them to the job's
  `warnings`.
- Tests in `crates/autobahn-client/tests/dispatch.rs`:
  `dispatch_uses_the_current_client_toml` and
  `unparsable_client_toml_keeps_the_last_good_config`. With `refresh` not
  storing the parsed config, both fail (model-a recorded instead of model-b
  and model-c).
- `docs/design.md` ("Config reload") and CHANGELOG.

## Decisions

- This reverses the decision in `docs/design.md` (subsection 7, as of 0.1.10)
  that client.toml is not reloaded. The reason is above.
- Not reloaded: the server URL and the MCP instructions. Recovery and
  pending-upload resumption re-read client.toml and take a worker from it,
  falling back to the start-up config (AB-116), so token rotation reaches
  them. A `token_env` value is read from the environment at start. Removing a
  worker from the file does not stop its start-up token being used; revoke
  it on the server.
- Staleness is detected by comparing file text, so a comment-only edit also
  warns.

## Not changed

Running jobs keep the spec they started with.
