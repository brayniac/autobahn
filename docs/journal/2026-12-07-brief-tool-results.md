---
status: shipped
opened: 2026-12-07
updated: 2026-12-08
task: AB-150
branch: task/ab-150
prs: []
commits: []
---
# Brief tool results: no echoes, `detail` on read tools

## Goal

Each tool result enters the caller's context and is re-read on every later
turn. A lead session of 2026-12-07 measured 480k characters of autobahn and autobahn-client results, 181k of it text the caller
wrote in the same call (`checkpoint` 55k, `review_attempt` 48k,
`complete_task` 44k, `create_task` 28k, `update_task` 6k). The task body
gives these figures; the transcript is not in the tree. The commits are
this entry's PR.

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
  the history). Keeping full is forced while 0.1.14 clients exist: their
  `get_task` calls pass no `detail` and `last_claim` in
  `crates/autobahn-client/src/checkpoints.rs` reads the claim events from the
  history. The client of this change passes `detail: "full"` explicitly on its
  own `get_task` calls (`checkpoint`, `last_claim`, the lease check and the
  dispatch and supervisor reads);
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
- The service layer and the REST API return what they returned; only `mcp.rs`
  and the client's tool layer reshape results.
- Compatibility order: clients first, then the server, with no shim (lead
  decision, 2026-12-08). Keeping `body` in the acknowledgement would bring back
  the echo this task removes. A new client works against a 0.1.14 server.
- `JobBrief` carries `model`, which lead-suspend reads from the job list.

## Consumers checked

- Client code parsing server results: `write_handoff` was parsed as a
  `Handoff` in `Client::checkpoint` (lib.rs, the `lapsed` branch and the
  plain-handoff branch: `serde_json::from_value::<Handoff>(sent)`). The 0.1.14
  client fails there with `missing field 'body'` after the handoff is recorded;
  calling `checkpoint` again with the same body returns the recorded handoff.
  The new client reads the acknowledgement (`HandoffAck`). The supervisor
  reads `["id"]` (supervisor.rs, `recorded = v["id"]`), which the
  acknowledgement keeps, so it works with both server versions. `complete_task` is read for `["state"]`, `["ref"]`,
  `["project"]` (all kept). `release_task` and `get_task` unchanged.
- Tests: `crates/autobahn-client/tests/handoff.rs` asserted `handoff.body` and
  `agent`; changed to the acknowledgement (agent kept in `HandoffAck`).
  `complete.rs` gains a no-body assertion. `crates/autobahn-server/tests/mcp.rs`
  calls `project_brief` and `write_handoff` over MCP and still passes (it reads
  fields the acknowledgement and the brief keep). Other server tests call the
  service layer. The full workspace suite passed.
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

- Brief `get_task` as the default: 0.1.14 clients call `get_task` with no
  `detail` and `last_claim` needs the history. Reopen when no client older
  than this change is in use.
- Brief `claim_task`, `release_task` and `log_progress`: the client reads the
  task and its lease from them. Reopen when the client stops reading the task
  from them.
- Brief `wait_job`: it is the usual way a lead reads a finished job and wants
  the handoff body. Reopen if `wait_job` results show up as a large share in a
  lead-session measurement.
- An opt-in brief (`detail` defaulting to full on write tools) or a
  compatibility shim keeping `body` in the acknowledgement: either keeps the
  echo for every caller that does not opt in. Reopen if a deployment cannot
  upgrade clients before the server.

## Left to do

- Record the real lead-session before/after with `scripts/tool-result-sizes`.

## Verification

- `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets
  --locked -- -D warnings`, `cargo test --workspace --all-targets --locked`:
  all pass (667 tests in the workspace run, 0 failed).
- Mutation: `brief_task` returning `t.clone()` fails
  `crates/autobahn-client/tests/handoff.rs` (the released task has no `body`
  or `acceptance`); it passed every test before that assertion was added.

## Compatibility

Upgrade the clients first, then the server. A client older than this change
fails a `checkpoint` without `release` against a new server, after the handoff
is recorded (it cannot parse the acknowledgement as a handoff). A new client
works with an old server. CHANGELOG, Upgrading from 0.1.14.
