---
status: shipped
opened: 2026-12-12
updated: 2026-12-13
task: AB-179
branch: task/ab-179
prs: []
commits: [653bcfe, 2b1c52e, eb6bb2c, 7bae858, 6cf2af6, ecdbbd6]
---
# The lead-usage default follows the session making the call

## Goal

`record_lead_usage` (autobahn-client) took its session id from
`CLAUDE_CODE_SESSION_ID`, the session the client's process started with.
After `/clear` Claude Code writes a new transcript, so the default found
nothing new and the 30-minute background recording kept reading the old
session. Two leads saw this on 2026-12-11, as reported in AB-179. The task
also asked that the background recorder follow whatever a call records.

Prior work: [2026-12-10-lead-usage.md](2026-12-10-lead-usage.md) (what
`record_lead_usage` sends and when), [2026-12-11-review-usage.md](2026-12-11-review-usage.md)
(the subagent transcripts and per-(session, agent) marks).

## What changed

- First attempt (653bcfe): when the default had nothing new, record the
  transcript in the same project directory with the latest assistant
  message. A review (2026-12-13, verdict fix first) showed it recording a
  concurrent session open in the same directory, switching from an empty
  default to a transcript of any age, and never switching while the
  default still had a tail. 7bae858 replaces it.
- Capture (7bae858,
  `crates/autobahn-client/tests/fixtures/claude-code-mcp-tool-call.json`):
  Claude Code 2.1.346 sends `_meta: {"claudecode/toolUseId": "toolu_...",
  "progressToken": N}` with each `tools/call`. A logging stdio MCP server
  searched the profile's transcripts when the call arrived and found the
  assistant line holding that `tool_use` block already written (line
  timestamp 06:25:00.498Z, scan at 06:25:02.886Z).
- `crates/autobahn-client/src/lead_usage.rs` (7bae858):
  - `transcripts_holding_tool_use`: the session transcripts under
    `<profile>/projects/*/*.jsonl` modified in the last 10 minutes (at most
    64, newest first) whose last 256 KiB hold an assistant `tool_use` block
    with the call's id.
  - `Client::record_lead_usage_default(profile, project, default,
    tool_use_id)`: with exactly one holder that is not the default, it
    records the default's new messages, then the holder's, and sets
    `switched_from` and `default_session`. With no id, or none or several
    holders, it records the default and the note says which case it was.
  - `note()` no longer claims the session is stale; it says "nothing new
    since the last recording" and the latest message's time. Only the
    default path adds why no other session was taken.
  - `LeadCadence::follow(asked, recorded, project)`: stops `asked`'s timer
    when the call recorded another session and starts one for the session
    recorded. Each timer carries a generation, so a session's stopped timer
    still exits if a later call starts a new timer for that session.
- `crates/autobahn-client/src/mcp.rs` (7bae858): the handler reads
  `claude_tool_use_id` from the request's `_meta` and takes the default
  path only when no `session_id` was passed; the timer decision is
  `LeadCadence::follow`.
- Tests (6cf2af6): `crates/autobahn-client/tests/lead_usage.rs` covers a
  concurrent session with a later message, the default's tail recorded
  before the switch, an empty default beside an unrelated transcript, a
  call with no tool-use id, two transcripts holding the id, a missing
  default transcript, and the MCP tool over stdio with and without
  `session_id`. Unit tests in `lead_usage.rs` cover `LeadCadence::follow`
  and matching the fixture's line.
- Docs: CHANGELOG under Unreleased/Fixed; `docs/design.md` (the lead-usage
  section); lead-resume step 1 and lead-suspend keep the manual
  `session_id` step for the cases the note names.

## Decisions

- Ownership is the tool-use id. A transcript is taken only when it holds
  the `tool_use` block of the call being served, so a concurrent session in
  the same directory is never recorded, however recent. The review's
  proposal (tool name, `project` and a timestamp within seconds) was not
  needed once the capture showed the exact id.
- Every project directory is searched, filtered by modification time. The
  id is unique to the call, so another directory's transcript cannot match
  by accident, and a default whose transcript file does not exist no longer
  stops the call.
- The default's new messages are recorded before switching. The first call
  after `/clear` otherwise leaves them unrecorded, since the background
  timer leaves the default.
- A call with `session_id` records that session; the tool-use id is not
  read.
- Timers are per session, not per project. A session's timer runs until the
  process exits or a call without `session_id` switches away from it;
  timers for other sessions, including ones a call named explicitly and
  earlier sessions of this process, keep running.

## Ruled out

- Choose by the latest message or the newest modification time (653bcfe).
  Two Claude Code sessions in one project directory are common on the
  dispatching machine; a reviewer's test recorded the other session.
  Recency does not identify the caller. Reopen: no condition; the tool-use
  id replaces it.
- Read a session id from each MCP request. Claude Code sends none; the
  capture shows only `claudecode/toolUseId` and `progressToken` in
  `_meta`. Reopen if Claude Code adds a session id there.

## Left to do

- A call made by a subagent holds its `tool_use` in
  `<session>/subagents/agent-*.jsonl`, which is not searched, so it records
  the default. Leads call this tool themselves. Since c08857e it is
  searched and the call records the parent session; see
  [2026-12-13-lead-usage-ownership-search.md](2026-12-13-lead-usage-ownership-search.md).
- The default's remaining days, when more than one call sends
  (`default_session.more`), are recorded only by a call that names it.
- `/clear` is the only case observed. Whether a resume or a restart keeps a
  stale `CLAUDE_CODE_SESSION_ID` was not checked; the tool-use search
  covers them if it does.

## How to verify

```sh
cargo test -p autobahn-client
cargo clippy --locked --workspace --all-targets -- -D warnings
```

Mutations that each turn a test red: removing `self.remove(asked)` in
`LeadCadence::follow`; `if given.is_some()` changed to `if false` in the
`record_lead_usage` handler; dropping the `holds_tool_use` filter in
`transcripts_holding_tool_use`; skipping the default's recording before the
switch.
