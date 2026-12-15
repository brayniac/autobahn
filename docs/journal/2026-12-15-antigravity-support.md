---
status: shipped
opened: 2026-12-15
updated: 2026-12-15
prs: []
---
# Antigravity support for `autobahn-skills`, `notices`, and `connect-agent`

Status: shipped. `plugins/autobahn-skills` now loads natively in both Claude
Code and Antigravity (`agy`), `autobahn-client notices` speaks Antigravity's
hook protocol (`--hook antigravity`), and `scripts/connect-agent agy <label>`
installs the plugin and registers both MCP servers.

## Goal

Let users connect Antigravity (`agy`) to an autobahn server with the same
skills, MCP servers (`autobahn` HTTP and `autobahn-client` stdio), and failed-job
notices that Claude Code users get, without breaking or duplicating the Claude
Code plugin layout.

## What landed

- `plugins/autobahn-skills/.antigravity-plugin/plugin.json`: native Antigravity
  plugin manifest alongside `.claude-plugin/plugin.json` (version kept in step
  with `.claude-plugin/plugin.json`, checked by
  `crates/autobahn-client/tests/skill.rs`).
- `plugins/autobahn-skills/hooks.json`: root Antigravity hook config running
  `autobahn-client notices --hook antigravity` on `SessionStart`,
  `PreInvocation`, and `Stop`. Claude Code continues to read
  `plugins/autobahn-skills/hooks/hooks.json`.
- `crates/autobahn-client/src/notices.rs`: `--hook antigravity`,
  `antigravity_hook_output`, and `run_antigravity_hook`. Reads `hookEventName`
  and `conversationId`, skips `PreInvocation` when `invocationNum > 0`, skips
  `Stop` when `continuationActive` is true or `terminationReason` is neither
  empty nor `NO_TOOL_CALL`, injects notices as `injectSteps[].systemMessage` on
  `SessionStart`/`PreInvocation` and `{"decision": "continue", "reason": ...}`
  on `Stop`, and prints `{}` on no-ops and early exits (`AUTOBAHN_WORKER` set,
  missing `HOME`/profile) so protojson parsing never sees empty stdout.
- `crates/autobahn-client/tests/notices.rs`: end-to-end CLI test for
  `notices --hook antigravity` confirming `AUTOBAHN_WORKER` returns `{}`
  without consuming notices and lead `PreInvocation`/`Stop` events report and
  mark seen.
- `scripts/connect-agent`: `agy <label>` target mapping to actor `antigravity`,
  validating and installing `plugins/autobahn-skills` via `agy plugin install`,
  reading the previous token from `~/.gemini/config/mcp_config.json`, and
  registering both MCP servers with `agy mcp add`.
- `README.md`, `docs/agents.md`, and `CHANGELOG.md`: Antigravity setup,
  live-checkout `~/.gemini/config/plugins.json` option, notices hook
  documentation, and headless `agy -p` worker separation via `--settings`
  `permissions.deny` and `--disable-slash-commands`.

## Decisions

- **Separate Antigravity manifest and root `hooks.json` instead of relying on
  Claude-plugin import staging.** Antigravity's `agy plugin install` can stage
  a pure `.claude-plugin/` directory, but staged hooks still run Claude's
  `--hook claude` JSON contract and `UserPromptSubmit` event, which do not work
  in Antigravity. Placing `.antigravity-plugin/plugin.json` and root
  `hooks.json` beside `.claude-plugin/plugin.json` and `hooks/hooks.json` gives
  both tools native configs sharing one `skills/` tree.
- **`--hook antigravity` returns `{}` rather than empty stdout on no-op.**
  Antigravity parses hook stdout strictly as protojson; emitting `{}` on a
  no-op or skipped event avoids parse-error log noise while allowing the hook
  event to proceed.
- **Reuse existing `profile_dir` default (`CLAUDE_CONFIG_DIR`, else
  `~/.claude`).** Both the `autobahn-client` MCP server and the `notices` hook
  run in the same environment with `CLAUDE_CONFIG_DIR` unset, so they resolve
  to the same profile string automatically (matching pi's behavior in
  `docs/agents.md`).
- **Separate headless `agy` workers with `--settings` `permissions.deny` and
  `--disable-slash-commands`.** Verified live on `agy -p` that
  `--settings '{"permissions":{"deny":["mcp(autobahn/*)","mcp(autobahn-client/*)"]}}'`
  blocks `autobahn/whoami` inside Antigravity's permission engine even when
  `--dangerously-skip-permissions` is passed. `settings.json` has no keys to
  disable MCP server startup or plugins, so servers still connect and list
  their tools, while calls are denied and `autobahn-client notices --hook
  antigravity` returns `{}` immediately under `AUTOBAHN_WORKER`.

## Ruled out

- **Separate config directory via `ANTIGRAVITY_CONFIG_REL_DIR`.** Undocumented;
  tested `ANTIGRAVITY_CONFIG_REL_DIR=.gemini/nonexistent-probe` and
  `ANTIGRAVITY_CONFIG_REL_DIR=nonexistent-probe` with `agy mcp list` and
  `agy plugin list`, and both still read `~/.gemini/config/`. Reopen if `agy`
  adds a documented config-directory flag or environment variable (comparable
  to `CLAUDE_CONFIG_DIR` / `CODEX_HOME`).
- **Separate `HOME` for headless `agy` workers.** Tested
  `HOME=/tmp/agy-home-probe agy login --status`, which exited 1
  (`not signed in; run 'agy login' to sign in`), while `agy mcp list` and
  `agy plugin list` were empty. Running workers under a separate `HOME` would
  require maintaining a separate login and redirecting `git`, `ssh`, `cargo`,
  `rustup`, and `gh` back to the real home directory. Reopen only if
  non-denial isolation (preventing MCP server startup or hiding tool names)
  becomes necessary and `agy` still lacks a config-dir override.
- **Single shared `hooks.json` for Claude Code and Antigravity.** The two tools
  expect incompatible top-level schemas (Claude Code uses `{"hooks": {...}}` in
  `hooks/hooks.json`; Antigravity uses named hook objects in root `hooks.json`),
  different event names (`UserPromptSubmit` vs `PreInvocation`), and different
  stdin/stdout JSON shapes. Reopen only if one of the tools adopts the other's
  hook schema.
- **Sharing `.claude-plugin/marketplace.json` with Antigravity.** `agy plugin
  validate ./.claude-plugin/marketplace.json` fails because Claude Code uses
  string `source` entries while Antigravity expects a structured `Source`
  object. Users install directly from `plugins/autobahn-skills` or register
  `plugins/` in `~/.gemini/config/plugins.json`. Reopen if Antigravity accepts
  string `source` fields in `marketplace.json` or if a dedicated Antigravity
  marketplace catalog is added.

## Verification

- `agy plugin validate ./plugins/autobahn-skills`: passed (`skills 6 · hooks 1`;
  expected warning that Claude Code's `hooks/hooks.json` is not loaded by
  Antigravity).
- `claude plugin validate ./plugins/autobahn-skills`: passed.
- `bash -n scripts/connect-agent`: passed.
- `cargo fmt --all -- --check`: passed.
- `cargo clippy --locked --workspace --exclude researcher --all-targets -- -D warnings`:
  passed.
- `cargo test --locked -p autobahn-client --lib notices::tests`: 31 passed, 0 failed.
- `cargo test --locked -p autobahn-client --test notices`: 11 passed, 0 failed.
- `cargo test --locked -p autobahn-client --test skill`: 6 passed, 0 failed.
- Live headless separation check: `agy -p` with `--dangerously-skip-permissions`
  and `--settings '{"permissions":{"deny":["mcp(autobahn/*)","mcp(autobahn-client/*)"]}}'`
  blocked `autobahn/whoami` in Antigravity's permission engine.
- Mutation checks: broke `"continue"` output, `invocationNum`,
  `continuationActive`, `terminationReason`, `AUTOBAHN_WORKER` early-exit `{}`
  output, and `.antigravity-plugin/plugin.json` version parity; each failed its
  targeted test and restored cleanly.

## Left to do

- Run `scripts/connect-agent agy <label>` against a live server and confirm
  end-to-end tool calls and notice injection in an Antigravity session.
- Reinstall `autobahn-client` (`cargo install --path crates/autobahn-client`)
  on machines that will run `autobahn-client notices --hook antigravity`.
