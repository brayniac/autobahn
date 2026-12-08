---
status: shipped
opened: 2026-12-07
updated: 2026-12-07
task: AB-150
branch: task/ab-150
prs: []
---
# Brief tool results: no echoes, `detail` on read tools

## Goal

Each tool result enters the caller's context and is re-read on every later
turn. A lead session of 2026-12-07 measured 480k characters (about 120k
tokens) of autobahn and autobahn-client results, 181k of it text the caller
wrote in the same call (`checkpoint` 55k, `review_attempt` 48k,
`complete_task` 44k, `create_task` 28k, `update_task` 6k). The task body
gives these figures; the transcript is not in the tree.

## What shipped

- Server write tools return acknowledgements (`crates/autobahn-server/src/brief.rs`,
  `HandoffAck` and `ReviewAck` in `crates/autobahn-types/src/lib.rs`):
  `create_task`, `update_task`, `complete_task` return ref, state, priority,
  lease and so on (`update_task` adds `changed`); `write_handoff` returns id,
  task, author, code, agent; `review_attempt` returns id, verdict and counts.
  `write_doc` already returned only the doc summary.
- Client `checkpoint` and `complete` return the same acknowledgements
  (`brief_task` in `crates/autobahn-client/src/lib.rs`).
- `detail` on `get_task`, `search_tasks`, `project_brief` (server) and
  `job_status`, `pickup` (client). Defaults and shapes are in docs/design.md,
  "MCP tools".
- The markdown `section` parser moved from the server's attention module to
  `crates/autobahn-types/src/markdown.rs`, so the client's brief `job_status`
  extracts Left to do and Open questions with the same rules as `attention`.
- Skills (autobahn, delegate, lead-resume, lead-suspend) say what the results
  contain and where `detail` applies.

## Decisions

- Defaults: `search_tasks` and `project_brief` brief (a scan needs title and
  state); `get_task` full (the client's own calls and the lead's review want
  the history; changing it would break `last_claim` in
  `crates/autobahn-client/src/checkpoints.rs`, which reads the claim events);
  `job_status` full for one job, brief for a list; `pickup` brief.
- `pickup` brief saves little: `claim_task` never returned history. It drops
  `created_by`, `created_at` and `updated_at` and keeps the full handoff, body
  and acceptance.
- `claim_task`, `release_task` and `log_progress` are unchanged. The client
  reads the lease from `log_progress` (supervisor.rs, the lease check) and
  `release_task` results, and they were not in the task's list.
  `release_task` still echoes the task body; a follow-up if it shows in
  measurements.
- `wait_job`, `dispatch`, `cancel_job`, `extend_job` still return the whole
  job, handoff body included. `wait_job` is the usual way a lead reads a
  finished job, so the full body is wanted there.
- Service layer and REST API unchanged; only `mcp.rs` and the client's tool
  layer reshape results. The client's own server calls (`get_task`,
  `list_handoffs`, `release_task`) are unaffected.

## Consumers checked

- Client code parsing server results: `write_handoff` was parsed as a
  `Handoff` in `Client::checkpoint` (lib.rs) and read for `["id"]` in
  supervisor.rs (`recorded = v["id"]`); both work with the acknowledgement,
  which has `id`. `complete_task` is read for `["state"]`, `["ref"]`,
  `["project"]` (all kept). `release_task` and `get_task` unchanged.
- Tests: `crates/autobahn-client/tests/handoff.rs` asserted `handoff.body` and
  `agent`; changed to the acknowledgement (agent kept in `HandoffAck`).
  `complete.rs` gains a no-body assertion. Existing server tests call the
  service layer and are unaffected. The full workspace suite passed.
- Skills: grep for `latest_handoff` and `["task"]` finds only `pickup`'s
  handoff, which stays full. No skill reads a field from a write result.
- scripts/ (`connect-agent`, `test-connect-agent`) and docs examples: no use of
  these results. `prompts/review/*.md` mention `findings` as the reviewer's
  own output JSON.

## Measurement

Scripted, not a real lead session (none was available to the worker):
`cargo test -p autobahn-server --test brief -- --ignored --nocapture
measure_result_sizes`. Workload: 9 tasks with 3000-character bodies and 1500
of acceptance, a 4000-character handoff, 5 findings and 8 claims. Characters
of the structured result, before (the stored row, or `detail: "full"`) and
after (default call). One run; the output is deterministic.

| Tool | Before | After |
|---|---|---|
| create_task | 4805 | 203 |
| update_task | 4805 | 222 |
| write_handoff | 4221 | 201 |
| complete_task | 4812 | 210 |
| review_attempt | 4414 | 204 |
| search_tasks (9 tasks) | 43301 | 3260 |
| project_brief | 47967 | 5018 |
| get_task | 11419 | 11419 (default full); 7521 with `detail: "brief"` |

`checkpoint` and `job_status` were not in the scripted run: the client tests
cover their shapes (`brief.rs` unit tests, handoff.rs). The real before and
after on a lead session is not recorded; `scripts/tool-result-sizes
<transcript.jsonl>` counts characters per tool result and is the way to
record it. `get_task` brief stays large because the task body is whole; the
cut is in the history and handoff.

## Ruled out

- Brief `get_task` as the default: the client's `checkpoint` reads claim
  events from the history (`last_claim`). Reopen if that moves to its own
  call.

## Left to do

- Record the real lead-session before/after with `scripts/tool-result-sizes`.
- Decide whether `release_task`, `claim_task` and `wait_job` should be brief.

## Compatibility

A client older than this change fails a `checkpoint` against a new server
(cannot parse the acknowledgement as a handoff). A new client works with an
old server. CHANGELOG, Upgrading.
