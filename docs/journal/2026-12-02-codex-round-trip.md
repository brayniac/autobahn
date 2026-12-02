---
status: shipped
opened: 2026-12-02
updated: 2026-12-02
task: AB-10
branch: task/AB-68
prs: [9]
---
# One task end to end through Codex

Status: shipped. A `codex exec` session picked up a test task, committed,
checkpointed and released it, and a Claude Code session picked it up from the
handoff. The run needed three command-line overrides; the failures behind them
are filed as tasks.

## Goal

Check that a Codex session can use autobahn: pick up a task, checkpoint with
release, and leave a handoff that a different agent can pick up (AB-10).

## What was run

- Codex: codex-cli 0.173.0, `CODEX_HOME=~/.codex`, connected with
  `scripts/connect-agent codex codex-ab10-test`. The token was revoked and
  the registration and skill links removed after the test.
- Test task AB-68: add one sentence to "Several Codex profiles" in
  `docs/agents.md`.
- `codex exec` from a fresh clone of this repository, three times. The final
  command is in docs/agents.md, "Codex headless".

| Run | Overrides | Result |
| --- | --- | --- |
| 1 | `-s workspace-write`, `approval_policy="never"` | `pickup` failed: `MCP tool call requires approval, but approval policy is never` |
| 2 | run 1 plus `default_tools_approval_mode="approve"` for both servers | `pickup` and `get_task` succeeded; `git fetch origin main` failed: `cannot open '.git/FETCH_HEAD': Operation not permitted` |
| 3 | run 2 plus `--add-dir <clone>/.git` and `sandbox_workspace_write.network_access=true` | Branch `task/AB-68`, commit 0e5f48d, `checkpoint` with release |

Run 3's handoff is 01a23828-ba08-7463-bb80-71993fde91af: author `brian/codex`,
agent `{agent: codex, model: gpt-6, machine: macbook.localdomain}`, no session
id, code `task/AB-68` at 0e5f48d8621e7a428e6dc79355e0d95fa4cf1e8d, which
`git ls-remote` showed on origin. Claude Code's `pickup` of AB-68 returned
`checked_out` at that commit, and `git rev-parse HEAD` in the checkout matched.

A further probe set `AUTOBAHN_WORKER=envprobe` and asked Codex for one
`checkpoint` call on a nonexistent task. Without
`mcp_servers.autobahn-client.env_vars=["AUTOBAHN_WORKER"]` the guard did not
fire and the client ran its push (a no-op: the commit was already on origin)
before the server call failed; with it, the client refused. The push and the
client's `git ls-remote` reached origin from a `-s read-only` session, so the
client is not under the sandbox's network block. No commit or branch was
created, so whether the client can write to `.git` under the sandbox is
untested.

## Decisions

- The overrides were passed with `-c` on the command line, not written to
  `config.toml`, so the test changed no standing Codex configuration beyond
  what `scripts/connect-agent` writes. Making them the default is AB-69 and
  AB-70.
- `network_access=true` was added together with `--add-dir`; it was not
  tested on its own.

## Ruled out

- `-s danger-full-access`: it would have removed every sandbox failure at
  once and hidden which one mattered. Reopen if AB-73 is rejected and a
  headless Codex worker needs to run without `--add-dir`.

## Left to do

Filed from this run:

- AB-69: `scripts/connect-agent codex` should set
  `default_tools_approval_mode = "approve"` for both servers.
- AB-70: `scripts/connect-agent codex` should set
  `env_vars = ["AUTOBAHN_WORKER"]` for autobahn-client.
- AB-71: Codex handoffs carry no session id.
- AB-72: `checkpoint` pushes before checking that the task exists and is
  leased to the caller.
- AB-73: `pickup` could create the task branch, so a sandboxed agent would
  need no write access to `.git`, if the client's git can write it under the
  sandbox (untested).
- AB-74: one `create_task` returned SQLITE_BUSY (`database is locked`) during
  this run.
