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

- The session whose id equals `dispatcher.session` is told as soon as the
  notice exists (`crates/autobahn-client/src/notices.rs`, `for_session`).
- Another session in the profile is told once `FALLBACK_DELAY` (30 minutes)
  has passed since the notice first existed, and only if the key is not in the
  dispatching session's seen marker (`<state_dir>/notices/<sha256>.seen`).
  This reaches someone when the dispatching session ended or was resumed under
  another id.
- A record with no `dispatcher.session` is told to every session in the
  profile, as before. `--any-profile` and `--all` are unchanged.
- `Notice` gained `since_ms`: the job's last state write for an ended job and
  for `supervisor_gone`, the deadline plus `OVERDUE_GRACE` for `overdue`, and
  the ctime of `release.rejected.json` for `release_rejected`.
- A `supervisor_lost` notice counts as taken when the dispatcher's marker holds
  `supervisor_gone` for the job, the same rule `take` applies to a session's
  own marker.

## Limits

- `supervisor_gone` has no recorded start; its `since_ms` is the last state
  write, which can be earlier than the moment the supervisor was lost, so the
  fallback can fire sooner than 30 minutes after the loss.
- The 30 minutes are a constant, not configurable.
- I did not test what a resumed session's `CLAUDE_CODE_SESSION_ID` is in the
  MCP server (the open question in `2026-12-03-notices-profile.md`); the
  fallback covers either answer.

## Tests

Unit tests in `notices.rs` with an injected `now_ms`: the dispatching session
at once, another session not before the delay, after the delay only when the
dispatcher's marker lacks the key, no recorded session to every session,
`--any-profile` and `--all`, and the delay counted from the overdue time.
