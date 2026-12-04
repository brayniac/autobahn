---
status: shipped
opened: 2026-12-03
updated: 2026-12-03
task: AB-123
branch: task/ab-123
prs: []
---
# Report a job only to the Claude Code profile that dispatched it

## Goal

`autobahn-client notices --hook claude` read every job under
`~/.local/state/autobahn/supervisors/` for every session. Two Claude Code
profiles on one machine share that directory, so a session in one profile was
told the task refs and errors of the other profile's jobs (AB-123). Report a
job only to sessions of the profile that dispatched it.

## What was built

- `State.dispatcher` (`crates/autobahn-client/src/jobfiles.rs`): `profile`,
  `client_config`, `session`. `Dispatcher::dispatch_with` sets it when it
  creates the `State` (`dispatch.rs`, `dispatcher_id`). Nothing else writes it;
  recovery and the supervisor read and rewrite the `State`, so it survives.
- `notices::collect` skips a job the `Scope` does not admit
  (`crates/autobahn-client/src/notices.rs`). `release_rejected` is inside the
  same loop, so it follows the rule.
- `--profile <dir>` and `--any-profile`. Default scope: the process's
  `CLAUDE_CONFIG_DIR`, else `~/.claude`, canonicalised when the directory exists
  (`jobfiles::profile_dir`).

## Findings

- Hook environment, captured 2026-12-03 with Claude Code 2.1.336
  (`crates/autobahn-client/tests/fixtures/claude-hook-env.txt`): a
  `SessionStart` and a `UserPromptSubmit` hook, and an MCP server process, each
  got `CLAUDE_CONFIG_DIR` as set for `claude -p`. The capture used an explicit
  `CLAUDE_CONFIG_DIR`. I did not capture the case where it is unset in the
  user's shell, so whether Claude Code exports `~/.claude` then is not verified;
  an unset variable falls back to `~/.claude` on both the dispatching and the
  hook side, so they agree either way.
- The MCP server process gets `CLAUDE_CODE_SESSION_ID`, equal to the hook's
  `session_id` in the same capture. So the dispatching session id is available
  without a server call.
- The client has no state-dir config key. `state_dir` comes from `--state-dir` or
  `AUTOBAHN_STATE_DIR` (`main.rs`); `notices` reads the same environment
  variable (`notices.rs`, `Args.state_dir`). A profile with its own state dir
  sets `AUTOBAHN_STATE_DIR` in its settings `env`. No code change was needed
  for that; docs/agents.md says so.
- `State.worker_actor` is the worker's actor (`whoami` with the worker's
  token, `dispatch.rs`). The dispatching lead's token is not held by the
  `Dispatcher`, so recording its actor needs a server call.

## Decisions

- A record with no `dispatcher` is not reported without `--any-profile`. The alternative,
  reporting it to every profile, repeats the leak for exactly the records that
  cannot be attributed, and it is the case that exists on every machine at
  upgrade. The cost: a job dispatched by an old client that fails after the
  upgrade is not announced without `--any-profile`. `--any-profile` reads it. Reopen if
  that loses a real failure; a fix then is a one-time `--any-profile` pass.
- The session id is recorded and not compared. A session changes with
  `/clear` and `/resume` while the MCP server process may keep the id it
  started with, so filtering on it would drop notices from a lead that is
  still the right audience. I did not test what the MCP process's value
  does across `/resume`. Reopen with that capture.
- The dispatching actor is not recorded (see Findings).
- No plugin version bump: the hook command is unchanged, and the filter is in
  the client. The `hooks.json` description changed.

## Verification

Tests: `a_job_is_reported_to_its_dispatchers_profile_only`,
`a_job_record_with_no_profile_is_not_reported_to_a_profile`,
`any_profile_reports_every_job`, `a_rejected_release_follows_the_jobs_profile`
(`notices.rs` unit tests); `a_hook_reports_a_job_only_to_its_dispatchers_profile`,
`a_hook_does_not_report_a_job_record_with_no_profile`,
`any_profile_reports_every_job_and_profile_overrides_the_environment`,
`the_captured_hook_and_mcp_environments_name_the_profile_and_session`
(`tests/notices.rs`); `a_recovered_job_keeps_its_dispatchers_profile` and
`a_job_dispatched_through_a_symlinked_profile_is_reported_to_that_profile`
(`tests/supervisor.rs`); `profile_dir_resolves_a_symlink_to_its_target`,
`profile_dir_unset_equals_home_dot_claude`,
`profile_dir_empty_config_dir_is_unset` and
`profile_dir_ignores_a_trailing_slash` (`jobfiles.rs` unit tests).

Mutations, each failing the tests named:

- `Scope::Profile` admits every job: the three profile unit tests.
- A missing dispatcher is admitted: `a_job_record_with_no_profile_is_not_reported_to_a_profile`.
- `main` always uses `Scope::Any`: the three hook tests in `tests/notices.rs`
  (the unit tests do not call `main`).
- `dispatch` does not set `dispatcher`: `a_recovered_job_keeps_its_dispatchers_profile`.
- `canonicalize` removed from `profile_dir`: `profile_dir_resolves_a_symlink_to_its_target`
  and the symlinked-profile test in `tests/supervisor.rs`.
- The `HOME` fallback without `.claude`: `profile_dir_unset_equals_home_dot_claude`.
- The trailing-separator strip removed: `profile_dir_ignores_a_trailing_slash`.
- The empty-string filter removed: `profile_dir_empty_config_dir_is_unset`.

No mutation drops the profile in recovery: no recovery code constructs a new
`State`, so the test covers the dispatch write and the read after recovery.
