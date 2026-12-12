---
status: shipped
opened: 2026-12-12
updated: 2026-12-12
task: AB-179
branch: task/ab-179
prs: []
commits: [653bcfe, 2b1c52e, eb6bb2c]
---
# The lead-usage default follows the transcript being written

## Goal

`record_lead_usage` (autobahn-client) took its session id from
`CLAUDE_CODE_SESSION_ID`, the session the client's process started with, so
after `/clear`, a resume or a restart it recorded nothing: Claude Code
writes a new transcript and the default one stopped growing. Two leads saw
this on 2026-12-11. The task also asked that the background recorder follow
whatever a call records.

Prior work: [2026-12-10-lead-usage.md](2026-12-10-lead-usage.md) (what
`record_lead_usage` sends and when), [2026-12-11-review-usage.md](2026-12-11-review-usage.md)
(the subagent transcripts and per-(session, agent) marks).

## What changed

- `crates/autobahn-client/src/lead_usage.rs` (653bcfe):
  - `Client::record_lead_usage_default`, for a session id the caller took
    as its default rather than as a choice. It records the default first
    and, when that left nothing new (`LeadUsageResult::windows` empty),
    looks for the live transcript beside it and records that one instead.
  - `live_beside`: the session of the transcript in the same project
    directory with the latest assistant message, when that is later than
    the default's. Candidates are the 32 most recently modified
    `<id>.jsonl` files with a valid session id (`LIVE_SCAN`).
  - `tail_last_message`: reads only the last 256 KiB (`TAIL_BYTES`) of a
    candidate to find its latest main-thread assistant message; the seek can
    cut the first line in half, so that line is dropped only when the file
    is longer than the tail.
  - `LeadUsageResult::switched_from`, the session id asked for when another
    was recorded. `LeadCadence::remove` drops the timer for it.
- `crates/autobahn-client/src/mcp.rs` (653bcfe): the `record_lead_usage`
  handler takes the default path only when the caller passed no
  `session_id`, and when the result's `session_id` differs from the
  environment's it removes that entry and starts the cadence for the session
  recorded, so the background timer follows the live session.
- Tests: `crates/autobahn-client/tests/lead_usage.rs` (a stale default with
  a live transcript beside it, a default that stops growing, a default that
  is the live one, and the MCP tool driven over stdio) and a unit test in
  `crates/autobahn-client/src/lead_usage.rs` for the cadence hand-over.
- Docs: CHANGELOG under Unreleased/Fixed; `docs/design.md` (the lead-usage
  section); the lead-resume and lead-suspend skills no longer tell the lead
  to look the session id up by hand in the common case.

## Decisions

- **The switch happens for a default only.** A `session_id` a caller passed
  is recorded as given, and the default is kept when it has a new message.
  Switching on a session the caller named would move usage between two real
  sessions on a guess.
- **"Live" means a later message, not a newer mtime.** The candidate with
  the latest assistant message wins, and it is taken only when that is later
  than the default's latest message; mtime only picks which 32 files are
  read. A transcript that is merely touched does not take the usage.
- **Reading the tail, not whole files.** A session transcript can be tens of
  megabytes; the latest message is in the last lines.
- The background timer follows the session recorded rather than switching on
  its own, so one session per project is still recorded and no second timer
  is started for a session nothing wrote to.

## Ruled out

- **Take the session id from each MCP request.** Claude Code sends no
  session id in a tool call (only Codex sends `_meta`), so there is nothing
  to read: the request carries the tool arguments alone. Reopen if Claude
  Code ever adds it.
- **Switch on the most recently modified file.** Two sessions can be open in
  one project directory, and the stale one is not always the older file; a
  message timestamp is what the caller asked for ("the transcript written
  last").
- **Scan every transcript in the profile.** Only the project directory of
  the default session is searched: another repository's session is not this
  project's usage.

## Left to do

- The seven `shared_state` and `git` tests in the autobahn-client lib failed
  on two consecutive full workspace runs while other autobahn jobs ran on
  the same machine; two later runs passed, and the base commit passes. They
  are timing-sensitive (FIFO reads, a git config lock under 5 s); if they
  fail in CI, re-run before blaming this change.
- A default whose transcript file does not exist at all still fails with
  "no transcript" from `find_session_transcript`; the switch only applies
  once a file exists. Whether that case needs the same treatment is not
  decided here.
- Nothing on the server side: the rows are project-level, so a switched
  session's usage lands in the same project either way.

## How to verify

```sh
CARGO_TARGET_DIR=/path/to/target cargo test -p autobahn-client
CARGO_TARGET_DIR=/path/to/target cargo clippy --locked --workspace --all-targets -- -D warnings
```

`crates/autobahn-client/tests/lead_usage.rs`:
`a_default_session_with_nothing_new_records_the_live_one_beside_it`,
`a_default_session_that_stops_growing_is_followed_by_the_session_beside_it`,
`a_default_session_that_is_the_live_one_is_recorded_as_given`,
`the_mcp_tool_records_the_live_session_not_the_one_it_started_with`;
`crates/autobahn-client/src/lead_usage.rs`:
`the_background_recorder_follows_the_session_recorded`.
