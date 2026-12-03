---
status: shipped
opened: 2026-12-02
updated: 2026-12-02
task: AB-69
branch: task/ab-69
prs: [16]
---
# Codex profiles: approval mode, AUTOBAHN_WORKER, and the session id

Status: shipped. `scripts/connect-agent codex` writes
`default_tools_approval_mode = "approve"` for both servers and
`env_vars = ["AUTOBAHN_WORKER"]` for `autobahn-client` (AB-69, AB-70), and
`autobahn-client` records the session id Codex sends in each tool call's
metadata, in place of any `session_id` the model passes (AB-71). Follows
[the Codex round trip](2026-12-02-codex-round-trip.md).

## Goal

Remove the command-line overrides AB-10 needed for `codex exec`, make the
headless-worker guard work under Codex without a per-worker `-c`, and find
whether Codex exposes a session id a handoff can carry.

## What changed

- `scripts/connect-agent`, codex branch: after `codex mcp add`, an `add_keys`
  function inserts the keys directly under each `[mcp_servers.<name>]`
  header. TOML does not allow adding a key to a table from later in the file,
  so they cannot be appended like the `http_headers` and `env` subtables. A
  re-run does not duplicate them, because the script removes both servers
  first and `codex mcp remove` drops the whole table, inserted keys included.
- `crates/autobahn-client/src/mcp.rs`: `pickup` and `checkpoint` take the
  request context; `codex_session_id` reads
  `_meta["x-codex-turn-metadata"].session_id`; when it is present it is
  recorded in place of the `session_id` argument, which is used otherwise
  (an empty argument counts as none).
- docs/agents.md ("Connecting a profile", "Doing it by hand", "Codex
  headless") and docs/design.md (the headless-worker guard, Handoffs).

## How the session id was found

Strings in the codex 0.173.0 binary name `CODEX_THREAD_ID` and
`CODEX_SESSION_ID`. A probe stdio MCP server, passed with `-c
mcp_servers.probe.*` (config.toml unchanged), logged its environment and
every request in a `codex exec --ephemeral -s read-only` run:

- The server's environment had no `CODEX_*` variable (only `HOME`, `PATH`,
  `USER` and similar).
- `initialize` carried only `clientInfo` (`codex-mcp-client`, `0.173.0`).
- `tools/call` carried `_meta.threadId`, `_meta.sessionId` and
  `_meta["x-codex-turn-metadata"]` with `session_id`, `thread_id`, `turn_id`
  and `model`; all three ids equalled the `thread.started` id
  (01a23933-b856-7a70-ae1f-8359c9b23d29).
- The model's shell had `CODEX_THREAD_ID` and `CODEX_SESSION_ID` set to the
  same id (an earlier probe run, thread 01a23932-f4b8-78d0-b161-1dca3fb2a75b).

## Verification

Codex runs, codex-cli 0.173.0, the owner's Codex login, profile connected
with `scripts/connect-agent codex codex-ab69-test` using this branch's client
build. Every run used `--ephemeral` and no `-c` for approval or `env_vars`.

| Run | Command (beyond `codex exec --ephemeral`) | Result |
| --- | --- | --- |
| r1 | `-s read-only -c approval_policy='"never"' 'call the autobahn whoami tool'` | `whoami` returned `brian/codex` |
| r2 | `AUTOBAHN_WORKER=x`, same flags, one `checkpoint` on AB-99999 | `checkpoint is refused: this process was started by dispatch (job x) ...` |
| r3 | `AUTOBAHN_WORKER=x`, same flags, one `pickup` of AB-88 | `pickup is refused: ...`; the task was not claimed |
| r4 | `-s workspace-write`, `--add-dir <clone>/.git`, no `network_access`; pick up AB-88, fetch, branch, edit, checkpoint | `pickup` succeeded; `git fetch origin main` failed: `Could not resolve host: github.com` |
| r5 | r4 plus `-c sandbox_workspace_write.network_access=true` | Branch `task/AB-88`, commit 75e526a, `checkpoint` with release; handoff 01a2393d-037f-743d-90c5-4d3e94e01e7c has `session_id` 01a2393c-84a3-7061-861b-ec2cf98df462, the run's thread id |

AB-88 is a throwaway task made for these runs. It is never merged; it is
canceled and `task/AB-88` deleted once AB-73's runs are done.

Tests: `a_codex_session_id_in_the_request_metadata_is_recorded` in
`crates/autobahn-client/tests/handoff.rs` runs the client binary over stdio
with the captured `_meta` and checks the claim and the handoff for six
cases: metadata only, metadata and an argument, an argument only, an empty
argument only, an argument with an empty id in the metadata, and neither.
Mutation checks, each of which failed it (vectors are the recorded claim
session ids, in case order): preferring the argument over the metadata
(`[thread, "guessed", "given", Null, "given", Null]`), keeping an empty
metadata id (`[thread, thread, "given", Null, "", Null]`), ignoring the
argument, keeping an empty argument, and ignoring both. Both vectors were
observed on the six-case test; the other three mutations were run on the
five-case version, before the empty-metadata case was added.
The Codex runs predate the metadata-first order, which only the test
covers. The connect-agent change was run twice against a scratch
`CODEX_HOME` with a stub `ssh`; `codex mcp get` showed both keys and the
file had one copy of each.

## Decisions

- `network_access=true` stays in the documented command: r4 showed the
  agent's own `git fetch` needs it. AB-10 had added it untested. Later:
  AB-73 removed it and `--add-dir` from the command, because `pickup` now
  does the fetch and branch (see
  [2026-12-02-pickup-task-branch.md](2026-12-02-pickup-task-branch.md)).
- Approval mode `approve` applies to interactive sessions as well, and to
  every tool on both servers (`dispatch` and the server's writes included);
  the key is per server and the script has no way to scope it to
  `codex exec`. docs/agents.md states this and how to undo it.
- The session id comes from the namespaced `x-codex-turn-metadata` key, not
  the bare `threadId`/`sessionId`, so a key another client sends with a
  different meaning is not picked up. `session_id` rather than the
  metadata's `thread_id`, because `codex exec resume` takes a session id;
  the two were equal in the top-level thread probed, and a sub-agent or
  forked thread, where they may differ, was not checked. Reopen if a handoff
  from a sub-agent records an id that does not resume. Not limited to
  `--agent codex`: the `x-codex-` prefix already restricts it to Codex.
- The metadata's id wins over a `session_id` argument. AB-71 asked to fill
  the id only when the caller passes none, and the first version of this PR
  did that. In two later runs testing AB-73 (threads
  01a2394d-9368-73e3-ab87-9c30395acc3a on throwaway task AB-89 and
  01a2394e-c6b8-7e02-8caf-0d156cf42121 on AB-90), the model passed as
  `session_id` the name of a scratch directory in its working path, and
  AB-89's handoff recorded it in place of the thread id. The metadata is set
  by Codex, not by the model. Reopen if the metadata's id
  turns out wrong for some thread kind (sub-agents, above).

## Ruled out

- Reading the session id from the client's environment: Codex passes a stdio
  server no `CODEX_*` variable (probe above). Reopen if a Codex version adds
  one.
- Filling `model` from `x-codex-turn-metadata.model`: the model passed
  `gpt-6` and `gpt-6.2` in different runs, while the metadata AB-71
  captured has `gpt-6.1-sol` (the `codex_meta` fixture in
  `crates/autobahn-client/tests/handoff.rs`; the metadata of those runs was
  not captured), so the argument is unreliable here too, but AB-71 asked
  only for the session id. Filed as its own task (AB-93). Later: AB-93
  made the metadata's model win over the `model` argument (see
  [2026-12-03-codex-model-metadata.md](2026-12-03-codex-model-metadata.md)).

## Left to do

- `--add-dir .git` is still needed until AB-73 has `pickup` create the task
  branch. Done in AB-73.
