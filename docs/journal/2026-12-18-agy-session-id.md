---
status: shipped
opened: 2026-12-18
updated: 2026-12-18
task: AB-1394
branch: task/ab-1394
prs: []
---
# Record the agy conversation id as the attempt's session id

## Goal

The AB-79 round trip (`docs/agents.md`) left no session id for an `agy` job. The stream-json
`init` event carries a `conversation_id`, and `agy --conversation <id>` resumes
it. Record that id, and only that id, so a later session can resume the run.
Prior work: `docs/journal/2026-12-15-agy-token-usage.md`.

## What landed

- `crates/autobahn-types/src/usage.rs`: `agy_conversation_id` reads the id from
  an `init` event and `is_conversation_id` bounds it (1 to 128 ASCII letters,
  digits, `-`, `_`).
- `crates/autobahn-client/src/dispatch.rs`: `attach_trajectory` sets
  `NewAttempt.agent_session_id` for `antigravity-stream-json` workers, reading
  the trajectory files line by line with the existing guards. The transcript
  is still left out of the request.
- `crates/autobahn-types/src/lib.rs`: `agent_session_id` on `NewAttempt` and
  `Attempt`.
- `crates/autobahn-server/migrations/0026_attempt_agent_session_id.sql` and
  `crates/autobahn-server/src/service/training.rs`: the `attempts` column,
  stored for every project and read back by `list_attempts`. An implausible
  value is dropped, not refused, so the attempt is not lost.

## Decisions

- **A new `attempts.agent_session_id` column, not `agent.session_id`.** On
  claims and handoffs `agent.session_id` is the dispatch job id (set at
  `dispatch.rs`, `session_id: Some(id.clone())`), which supervisor recovery and
  attempt groups match on, and `handoffs.session_id` is used to find a job's
  attempts (`training.rs` backfill, `docs.rs`). Overwriting it was already ruled
  out in the agy token-usage entry, with the reopen condition "if `attempts`
  gets a dedicated column"; this is that column.
- **The attempt, not the handoff or the claim.** One job writes one attempt
  (idempotency key per job), and the attempt already holds `job_id`, the agent
  and the usage read from the same stream. A claim exists before the worker
  has started, so it cannot know the id; a handoff can be written several
  times by a run, and a fallback handoff written by the client is not agent
  output.
- **A separate field, not `AgentInfo.session_id` reused on `NewAttempt`.** The
  client already puts the job id there, so the server could not tell the two
  apart.
- **Stored for every project.** An id is not transcript content; the column
  is not tied to training opt-in, like `job_id`.

## Ruled out

- **Reading the id server-side from an uploaded stream**: agy transcripts never
  reach the server. Reopen only if that policy changes.
- **Recording it on non-agy workers**: only agy's stream names a resumable
  conversation here. Reopen when another worker format reports a resumable id.

## Verification

- `agy_conversation_id_is_read_from_init_only` (types),
  `antigravity_stream_attaches_usage_only_without_transcript` (client, feeds a
  stream-json fixture and checks the id) and
  `agent_session_id_is_stored_and_implausible_ones_dropped` (server).
- Mutations, each seen red and reverted: (1) read the id from any event, not
  `init` only; (2) accept implausible ids; (3) store the id from the server
  side or drop it on the client (the end-to-end test in
  `crates/autobahn-client/tests/dispatch.rs`,
  `agy_worker_records_usage_without_transcript_content`); (4) keep the last
  `init`'s id instead of the first
  (`antigravity_first_init_conversation_id_wins`).
