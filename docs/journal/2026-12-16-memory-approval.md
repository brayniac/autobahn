---
status: shipped
opened: 2026-12-16
updated: 2026-12-16
task: AB-1085
branch: task/ab-1085
prs: []
---

# Memory 6: owner approval commands and the activation notice

Sixth of the 13 tasks of `docs/memory.md` Section 10 (AB-585). Follows [Memory 5](2026-12-15-memory-context.md) (AB-1084, `51342b58`).

## Goal

Give the owner dedicated CLI paths for reviewing, approving, retracting and verifying shared memories under a `kind = 'human'` actor (`autobahn-client`) or directly on the server database (`autobahn-admin`), add `memory-retract-actor` and `memory-impact` for incident response, and surface a 14-day `memory_activated` audit notice in `attention` and on the web UI overview that cannot be dismissed early.

## What changed

- **14-day activation notice (`1e8e6920`)**:
  - `crates/autobahn-types/src/memory.rs`: added `import_batch_id` to `Memory`.
  - `crates/autobahn-server/src/service/memory_attention.rs`: added `ACTIVATION_NOTICE_DAYS = 14`, `memory_activated` items in `Service::memory_attention` (derived from `memory_events` regardless of current memory status, grouping import batches, filtering by visibility and optional project), and `Service::recent_memory_activations_for_ui` (separate query for `scope = 'user'` that never selects `description` or `body`).
  - `crates/autobahn-server/src/service/attention.rs`, `service/memories.rs`, `service/memory_context.rs`, `service/mod.rs`, `mcp.rs`: added `"memory_activated"` to `ATTENTION_KINDS` and updated tool documentation.
  - `crates/autobahn-server/src/web/app.rs`, `web/mod.rs`, `web/src/pages/Overview.svelte`, `web/test/overview.test.ts`, regenerated `web/src/lib/types/api.ts`, rebuilt `crates/autobahn-server/web-dist/`: added `OverviewData::memory_activations` on `/` and `/overview.json`, excluding `--ui-exclude-project` projects and keeping `memory_activated` out of overview badges.
  - `crates/autobahn-server/tests/memory_delivery.rs`: updated `rules_of_two_repositories_do_not_compete` to assert no `owner_rules_over_cap` items because newly written owner rules now produce `memory_activated` items.
- **`autobahn-admin` commands (`b6afc78e`)**:
  - `crates/autobahn-server/src/service/memory_admin.rs`: `Service::retract_memories_by_actor` (single `BEGIN IMMEDIATE` transaction retracting `active` and `proposed` rows authored by the target actor at or after `since_ms`, reporting `superseded` rows without mutating `superseded_by` links) and `Service::memory_impact` (works on any status, lists first-order `delivered = 1` attempts with latest review verdict and `training_eligible`, and second-order memories created at or after the first delivered attempt from affected tasks or affected attempt actors).
  - `crates/autobahn-server/src/main.rs` and `crates/autobahn-server/debian/autobahn-admin`: added `memory-approve`, `memory-retract`, `memory-retract-actor` and `memory-impact` (`--user` defaults to `AUTOBAHN_ADMIN_BY`, `SUDO_USER` or `USER` when matching a user handle; `memory-approve` passes `MemoryRoute::Admin`).
- **`autobahn-client` commands (`33c3c43f`)**:
  - `crates/autobahn-client/src/config.rs`: added `[memory]` (`human_token_cmd: Option<Vec<String>>`).
  - `crates/autobahn-client/src/tracker.rs`: marked `get_memory` as `Repeat::Safe`.
  - `crates/autobahn-client/src/memory_cli.rs`, `lib.rs`, `main.rs`: added `memory-pending`, `memory-approve` (single/multi id, `--retract --reason`, re-scoping/edit/conflict-override flags, `--batch <batch-id>`), and `memory-verify`. Uses `SecretToken` (redacted `Debug`, no `Display`), reads only from `--token-stdin`, `--human-token-file` (0600), `[memory] human_token_cmd` (argv array, no shell), or `$XDG_CONFIG_HOME/autobahn/human-token` / `~/.config/autobahn/human-token` (0600), never accepts `--token` and never reads `AUTOBAHN_TOKEN`, and checks `whoami` returns `actor.kind == "human"` before any action. `--batch` snapshots displayed `(id, updated_at)` pairs before confirmation and sends `review_memory` only for that snapshot without re-querying.
- **Tests and docs (`0cb7c872`, `563d010c`, and this commit)**:
  - `crates/autobahn-server/tests/memory_admin.rs`, `crates/autobahn-server/tests/web.rs`, `crates/autobahn-client/tests/memory_cli.rs`.
  - `docs/memory.md`, `docs/design.md`, `README.md`, `CHANGELOG.md`.

## Decisions

- **All three client commands enforce the human-token check and share one token-loading path.** `docs/memory.md` named the human-token sources under `memory-approve` and `memory-verify`; extending the exact same check to `memory-pending` prevents an agent token from being accepted by any owner-approval subcommand and matches the task specification. `docs/memory.md` was updated to match.
- **Separate SQL query for `scope = 'user'` web UI activations.** Rather than selecting `description` and blanking it in Rust, `Service::recent_memory_activations_for_ui` uses a second query for `scope = 'user'` that never selects `description` or `body`, matching the defense-in-depth requirement of `docs/memory.md` Section 3.
- **Web UI activations sit on `/` and `/overview.json`, outside overview badges, and respect `--ui-exclude-project`.** Putting them in a dedicated section on the overview makes every activation visible on the main status page without turning the 14-day audit notice into a permanent unread badge, and hides excluded projects consistently with the rest of the UI. `docs/memory.md` was updated with these specifics.
- **`autobahn-admin` `--user` resolution.** Write commands (`memory-approve`, `memory-retract`, `memory-retract-actor`) default `--user` from `AUTOBAHN_ADMIN_BY`, `SUDO_USER`, or `USER` when it matches a user handle in the database, and require `--user <HANDLE>` explicitly otherwise. `docs/memory.md` was updated to document this.
- **`--token-stdin` with `--batch` reads the token on the first line and confirmation on the next line.** Reusing one buffered reader lets non-interactive scripts pipe `<token>\ny\n` cleanly without reopening stdin or passing the token as an argument.
- **Conflict/edit flags on `memory-approve` and `--batch`.** Supporting `--allow-similar`, `--distinct-reason`, and single-item edit/re-scope flags on `memory-approve` lets the owner resolve conflict refusals directly from the CLI without falling back to an agent MCP session.

## Ruled out

- **Accepting `--token` or falling back to `AUTOBAHN_TOKEN` in `memory-pending`/`memory-approve`/`memory-verify`**: violates the constraint that tokens are never passed on a command line and keeps agent tokens out of owner approval commands. Reopen only if the threat model in `docs/memory.md` Section 3 changes.
- **Passing `human_token_cmd` through `sh -c`**: introduces shell-quoting and injection hazards for keychain commands. Using an argv array (`Vec<String>`) matches the worker command pattern in `client.toml`. Reopen only if a platform keychain helper requires shell evaluation that cannot be wrapped in a script.
- **Allowing `memory-retract-actor` to break `superseded_by` chains**: mutating superseded rows would corrupt audit history; leaving them untouched and listing them in stdout preserves provenance as specified in `docs/memory.md` Section 4.

## Verification

- `cargo fmt --all -- --check` (passed on `563d010c`).
- `cargo clippy --locked --workspace --all-targets -- -D warnings` (passed on `563d010c`).
- `ulimit -n 4096 && cargo test --locked -p autobahn-types -p autobahn-server -p autobahn-client` (passed on `563d010c`; macOS default `ulimit -n` of 256 causes unrelated `dispatch` tests to hit `Too many open files`).
- `./scripts/ci-web.sh` (passed on `1e8e6920`: eslint, prettier, svelte-check, 152 vitest tests, vite build, web-dist diff check).
- **Mutation checks**:
  1. Broke the human-token check (`kind != "human"`) in `require_human_actor` (`crates/autobahn-client/src/memory_cli.rs`): failed `agent_token_is_refused_by_all_owner_memory_commands` and `memory_cli_binary_token_handling_and_end_to_end` in `crates/autobahn-client/tests/memory_cli.rs`; restored and re-passed.
  2. Replaced the snapshotted `(id, updated_at)` approval loop in `approve_batch_with` (`crates/autobahn-client/src/memory_cli.rs`) with a re-query of the batch after confirmation: failed `batch_approve_prints_every_item_handles_refused_and_never_approves_rows_added_or_edited_after_listing` in `crates/autobahn-client/tests/memory_cli.rs`; restored and re-passed.

## Left to do

- Items 7 to 13 of `docs/memory.md` Section 10 (dispatch delivery, client cache/checkout, prompt guidance, import/export, and evaluation).
