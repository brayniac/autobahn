---
status: shipped
opened: 2026-12-21
updated: 2026-12-21
task: AB-2241
branch: task/ab-2241
prs: [255]
commits: [9412abca, 49f90902]
---
# record_lead_usage under pi needs session_id, and reads custom session dirs

## Goal

Fix two wrong assumptions of
[2026-12-20-lead-usage-pi-session.md](2026-12-20-lead-usage-pi-session.md)
(AB-2226, PR #254, not released), found by the review of the 0.1.34 release:
that pi gives an MCP server its session id in `PI_SESSION_ID`, and that a
custom session directory has a subdirectory per working directory.

## What pi does

Read in the installed pi 1.5.0 (`@earendil-works/pi-coding-agent`) on
2026-12-21. The review confirmed the first point by running pi's bash tool
from a script, and the second by starting pi with a stub MCP server.

- `dist/core/tools/bash.js`, `resolveSpawnContext`, deletes `PI_SESSION_ID`
  and `PI_SESSION_FILE` from the environment and sets them again for the one
  command it runs.
- `pi-mcp/dist/transports/stdio.js` starts an MCP server with
  `{ ...process.env, ...this.options.env }`, where `options.env` holds only
  the `env` of the server's `mcp.json` entry
  (`dist/extensions/mcp/runtime.js`). So a client under pi has no
  `PI_SESSION_ID`, or one inherited from the pi session whose shell started
  this pi. `PI_CODING_AGENT_SESSION_DIR` does reach the client.
- `dist/core/session-manager.js` writes
  `<session dir>/<file timestamp>_<session id>.jsonl`.
  `SessionManager.create` uses a given session directory as it is, and
  `<agent dir>/sessions/<encoded cwd>` otherwise.

## What changed

- `crates/autobahn-client/src/mcp.rs`: the default session comes from
  `CLAUDE_CODE_SESSION_ID` only. Without it and without `session_id` the
  call fails, and the error says to run `echo $PI_SESSION_ID` with the shell
  tool and pass the result.
- `crates/autobahn-client/src/lead_usage.rs`: `PiSessions` loses `hint` and
  gains `custom`, set when the directory is `PI_CODING_AGENT_SESSION_DIR`.
  `find_pi_session_transcript` then looks directly in the directory as well
  as one level down. A miss names the directories searched and says that a
  session stored elsewhere is not found.
- `mcp.rs` also ignores `CLAUDE_CODE_SESSION_ID` when the client runs with
  `--agent pi`, or when `PI_CODING_AGENT` is set and the call has no Claude
  Code tool-use id. The review found that pi 1.5.0 passes an inherited
  `CLAUDE_CODE_SESSION_ID` to its MCP servers, and that the client, given that
  environment and no `session_id`, recorded the Claude Code session.
- `crates/autobahn-types/src/lead.rs`: a pi session with a `parentSession` is
  counted from its header's time. pi's `forkFrom` and `createBranchedSession`
  copy the parent's entries with their ids and times. The review recorded a
  parent and its fork and got 11 input tokens where 6 were used.
- `lead-resume` and `lead-suspend` say how to get the id under pi; the
  plugin goes to 0.4.16 in both manifests.
- `docs/design.md` ("Lead-session usage"), `docs/agents.md` (pi), the
  unreleased CHANGELOG entry and the AB-2226 journal entry are corrected.

## Decisions

- An inherited `PI_SESSION_ID` is not used even as a fallback: it names the
  wrong session, and its usage would be recorded under this project.
- One level down is still searched in a custom directory, so pointing the
  variable at a default-layout `sessions` directory works.
- `PI_CODING_AGENT` alone does not decide: a Claude Code started from pi's
  shell inherits it, and its calls carry a tool-use id.
- The `PI_CODING_AGENT` condition applies to `--agent claude-code` too, because
  a pi `mcp.json` copied from Claude Code's registration has that value. A
  Claude Code that sends no tool-use id, started from pi's shell, therefore has
  no default and must pass `session_id`.
- Messages copied into a fork are left to the parent session. If the parent
  is never recorded, they are not counted.
- In the default directory a file at the top is not taken: pi does not write
  one there.

## Ruled out

- Reading `sessionDir` from pi's settings files. The client would have to
  follow pi's user and project settings and still miss `--session-dir`.
  Reopen if a lead keeps its sessions with that setting.

## Left to do

- pi expands a leading `~` in `PI_CODING_AGENT_SESSION_DIR` and
  `PI_CODING_AGENT_DIR`; the client does not, so a value with a literal `~`
  finds nothing, and the error shows it.

## How to verify

```sh
cargo test -p autobahn-client -p autobahn-types
cargo clippy --workspace --all-targets -- -D warnings
```

Mutations each turning a test red (checked 2026-12-21): the `PI_SESSION_ID`
fallback restored, `CLAUDE_CODE_SESSION_ID` not read, and the advice removed
from the error (`the_mcp_tool_does_not_default_to_an_inherited_pi_session_id`);
no lookup directly in the custom directory, none one level down, and no
`~/.pi/agent/sessions` default
(`the_mcp_tool_finds_a_named_pi_session_where_pi_stores_it`); a direct lookup
in the default directory, and the first of several matches taken
(`a_custom_session_dir_holds_transcripts_directly_or_one_level_down`); no
header check (`finds_a_pi_session_transcript_by_session_id`); a miss not
naming the custom directory (`a_pi_miss_names_the_directories_searched`).
