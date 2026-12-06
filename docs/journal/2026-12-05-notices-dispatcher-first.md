---
status: shipped
opened: 2026-12-05
updated: 2026-12-05
task: AB-136
branch: task/ab-136
prs: []
---
# Notices: tell the dispatching session first

## Goal

Several leads share one Claude Code profile on this machine (one
`CLAUDE_CONFIG_DIR`), so after AB-123 each heard of the others' failed jobs
(`2026-12-03-notices-profile.md`). Tell the dispatching session first and the
rest of the profile only after a delay (AB-136, owner decision 2026-12-05).

## Decision

- The session whose id equals `dispatcher.session`, or whose
  `CLAUDE_CODE_MESSAGING_SOCKET` equals the recorded `dispatcher.socket`, is
  told as soon as the notice exists (`crates/autobahn-client/src/notices.rs`,
  `for_session`). The socket is identical in the hook's and the MCP server's
  environment for one Claude Code process (`tests/fixtures/claude-hook-env.txt`,
  asserted by
  `the_captured_hook_and_mcp_environments_name_the_profile_and_session`; also
  seen on live sessions in review). It is expected to survive `/clear`, which is
  expected to change the hook's `session_id` but not the MCP server's
  `CLAUDE_CODE_SESSION_ID`; without it the dispatching lead would wait 30
  minutes for its own jobs after a `/clear` (the reason
  `2026-12-03-notices-profile.md` rejected session filtering). Dispatch records
  it in `dispatcher.socket` (`dispatch.rs`, `dispatcher_id`).
- "Taken by the dispatcher" is the key in the marker of `dispatcher.session`
  or in the marker named for the socket (`<sha256(socket)>.seen`), which a
  caller that matched by socket writes in `take_as`.
- Another session in the profile is told once `FALLBACK_DELAY` (30 minutes)
  has passed since the notice first existed, and only if the key is not in the
  dispatching session's seen marker (`<state_dir>/notices/<sha256>.seen`).
  This reaches someone when the dispatching session ended or was resumed under
  another id.
- A record with no `dispatcher.session` is told to every session in the
  profile, as before. `--any-profile` and `--all` are unchanged.
- `Notice` gained `since_ms`: the job's `ended_at_ms` (else its last state
  write) for an ended job, the last state write for `supervisor_gone`, the deadline plus `OVERDUE_GRACE` for `overdue`, and
  the ctime of `release.rejected.json` for `release_rejected`.
- A `supervisor_lost` notice counts as taken when the dispatcher's marker holds
  `supervisor_gone` for the job, the same rule `take` applies to a session's
  own marker.

## Ruled out

- A configurable delay: nobody asked for a different value and a setting needs
  its own validation and docs. Reopen when a deployment needs a delay other
  than 30 minutes.
- `CLAUDE_PID` as the process match: it differs between the hook's and the MCP
  server's environment (`tests/fixtures/claude-hook-env.txt`), so it never
  matches.

## Limits

- `supervisor_gone` has no recorded start; its `since_ms` is the last state
  write, which can be earlier than the moment the supervisor was lost, so the
  fallback can fire sooner than 30 minutes after the loss.
- The 30 minutes are a constant, not configurable.
- A socket path is named after the Claude Code process id and can be reused by
  a later process; that process is then treated as the dispatcher.
- A dispatcher marker is pruned after 14 days (`MARKER_TTL`); a notice for a
  job record still inside its window can then be announced again to the rest of
  the profile (`supervisor_gone` and `overdue` records do not age out).
- The `/clear` behaviour above is inferred, not captured: a process's
  environment is fixed at start and the socket is named after the Claude Code
  process id. Nobody has recorded the hook's `session_id` and the MCP server's
  environment before and after a `/clear`.
- pi or Codex started from a Claude Code shell inherits that process's session
  id and socket, so its jobs are told first to the parent Claude Code session.
- I did not test what a resumed session's `CLAUDE_CODE_SESSION_ID` is in the
  MCP server (the open question in `2026-12-03-notices-profile.md`); the
  fallback covers either answer.

## Tests

Unit tests in `notices.rs` with an injected `now_ms`: the dispatching session
at once, another session not before the delay, after the delay only when the
dispatcher's marker lacks the key, no recorded session to every session,
`--any-profile` and `--all`, and the delay counted from the overdue time.

Also: the dispatcher matched by socket under another session id, no other
session told after it takes the notice, no recorded socket keeps session-only
matching, the delay counted from `ended_at_ms` when `updated_at_ms` is later,
`supervisor_gone` taken then recorded `supervisor_lost`, and the rejected
release counted from its ctime. `tests/notices.rs` runs `notices --hook claude`
with a `session_id` and `CLAUDE_CODE_MESSAGING_SOCKET`.

## Left to do

Nothing.

## Verification

`cargo test -p autobahn-client --lib notices::` (29 passed) and
`cargo test -p autobahn-client --test notices` (9 passed), at the lead's fix
commit; the workspace gates pass.
