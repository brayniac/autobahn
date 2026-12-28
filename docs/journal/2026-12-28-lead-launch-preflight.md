---
status: shipped
opened: 2026-12-28
updated: 2026-12-28
task: AB-3647
branch: task/ab-3647
prs: []
---
# Lead launches bootstrap themselves: repo trust, credentials, no update prompts

## Goal

Owner direction 2026-12-28: the leads service
(`docs/journal/2026-12-27-lead-sessions-tmux.md`) had three manual steps
that each stop an unattended lead at an interactive prompt, which the
3-minute convert timeout then kills and counts as a death, so they only
surfaced as the "keeps dying" owner task. README said the repository "must
have been trusted once by hand in Claude Code, and its update and login
prompts dealt with". Remove all three with a preflight the loop runs
before tmux starts the CLI.

## What shipped

`crates/autobahn-client`:

- `src/leads/preflight.rs` (new): `Cli::of` (claude or other, from the
  program name), `LeadEnv` (`CLAUDE_CONFIG_DIR`, `HOME`,
  `CLAUDE_CODE_OAUTH_TOKEN` set, macOS keychain; a struct so tests pass a
  fake config dir), `trust` (find or seed the trust record),
  `credentials` (expiry check), `launch_env` (`DISABLE_AUTOUPDATER=1` for
  claude) and `evaluate`, whose `Outcome` gives `blocking()` and one line
  per check for `leads check`.
- `src/leads/mod.rs`: `Loop.preflight: Option<LeadEnv>`, set from the
  process environment by `run_every` and left `None` by `Loop::new`, so the
  existing loop tests (repo `/src/ab`) never touch the machine's real CLI
  config. `credentials_preflight` runs once a round (one login per client)
  and keeps the owner task and the `credentials` /
  `credentials-expiring` notices in step; per project the preflight runs
  before `decide`, its failure goes to the new `Input.preflight` and to the
  project notice `preflight`. The launch env gains the updater pin and
  `CLAUDE_CONFIG_DIR` when the service has it.
- `src/leads/decide.rs`: a failed preflight is a `Wait`, after the
  client-wide refusals, so it never launches and never counts a death.
- `src/leads/server.rs`: `LeadServer::close_owner_task` (`update_task`
  state `done`).
- `src/leads/state.rs`: `<state_dir>/leads/credentials-task.json`, the
  open credentials task and its kind (`expired` or `expiring`).
- `src/leads/cli.rs`: `leads check` prints `preflight: ok` or `FAILED, no
  launch` per project and a line per check, evaluated without writing.
- `src/config.rs`: `[leads] credentials_warn_hours` (default 48).
- `src/budget.rs`: `resolve_credentials_path` is `pub(crate)`, so the
  preflight reads the same file the budget does.

Docs: `docs/design.md` "The launch preflight (AB-3647)" and the
launch-condition, notice and `check` lists of "Lead sessions in tmux";
README "Automatic lead sessions"; CHANGELOG.

## Decisions

- Trust is written to the JSON file, not through a CLI command. Claude
  Code 2.1.358 (`claude --version` on the machine this was built on) has
  no `claude config` subcommand (`claude --help` lists none). The binary's
  own refusal text for an untrusted folder says to "set
  projects[...].hasTrustDialogAccepted: true", and the entries of folders
  trusted by hand in the machine's own `~/.claude.json` have
  `hasTrustDialogAccepted: true` (key names inspected, no values printed).
  The format is pinned by
  `preflight::tests::trust_absent_is_seeded_as_an_interactively_trusted_repo_has_it`,
  with `CHECKED_CLI_VERSION` naming the version. Reopen when a CLI version
  adds a supported command or changes the record.
- The global config file is `$CLAUDE_CONFIG_DIR/.claude.json`, else
  `~/.claude.json`: the binary's refusal text names `~/.claude.json`, and
  `CLAUDE_CONFIG_DIR` moves it with the rest of the profile. Not verified
  against a second profile on this machine (none had one).
- A trusted parent counts and the home folder does not: the binary's text
  says "no trust dialog will appear there because a folder above it is
  already trusted" and that "the home folder's trust is never recorded".
- A file or entry not of the expected shape fails the preflight, writes
  nothing, and raises the `preflight` notice, instead of rewriting a config
  the client does not understand.
- The login's expiry is the refresh token's (`refreshTokenExpiresAt`) when
  there is a refresh token. On this machine's file the access token's
  `expiresAt` was 4 hours away and the refresh token's 25 days (key names
  and times only read). Blocking on `expiresAt` would block nearly every
  launch after an idle night, though the CLI refreshes it at start. The
  budget's `token_of` keeps its own access-token check, since it sends that
  token itself.
- Only expiry fields are parsed: the tokens are matched as `IgnoredAny`,
  and a parse error's text is dropped since serde can quote a value. Tested
  by `credentials_never_report_a_token`.
- One owner task per login, not per project: the login is client-wide.
  It goes in the first enabled project led with claude, found or reused by
  title through the existing `owner_task`; the record file makes the
  near-expiry warning once per condition. A change of kind (expired then
  expiring) closes one task and opens the other.
- `CLAUDE_CODE_OAUTH_TOKEN` set, or no credentials file on macOS, is "not
  checked": the first has no expiry on file, and on macOS the CLI keeps its
  login in the keychain, which reading would go past expiry metadata.
- The updater pin is `DISABLE_AUTOUPDATER=1`, the variable Claude Code
  documents for it; the string is in the 2.1.358 binary. It is set for
  every claude launch, preflight or not, so the loop tests check it.
- The preflight runs every round for each project with no session, not
  only on a launch verdict, so the owner task clears when the login is
  fixed even with no demand and the trust record is seeded early.

## Ruled out

- `claude config set` to record trust: the command does not exist in
  2.1.358. Reopen if a later version brings a documented one.
- Reading the macOS keychain for the expiry: it means reading the
  credential item, more than expiry metadata. Reopen if the CLI exposes the
  expiry another way (`claude auth status` output, for one).
- Seeding the other fields a trusted entry has (`allowedTools`,
  `lastSessionId` and the like): they are the CLI's own state, not the
  trust decision.

## Verification

`cargo test --locked -p autobahn-client`: passes. Each guard was removed
once and its test failed:

- no `Input.preflight` in `decide`:
  `expired_credentials_block_the_launch_with_one_owner_task_and_no_death`
  and `an_unrecognized_trust_record_blocks_the_launch_with_a_notice` fail;
- no trust write: `the_preflight_seeds_repo_trust_before_the_launch`
  fails;
- no updater pin: `the_claude_launch_env_pins_the_updater_off`,
  `the_preflight_seeds_repo_trust_before_the_launch` and
  `a_launch_reserves_then_starts_the_session_with_its_env_and_prompt` fail;
- no once-guard on the task: `a_login_near_its_expiry_warns_once_and_launches`
  fails;
- no expiry comparison: the expired-credentials test fails.

Not shown: a real unattended launch on a fresh profile. The tests show the
seeded record matches the field an interactively trusted entry has; that
the CLI then shows no dialog rests on its own refusal text.

## Left to do

- A real launch on a fresh profile, to confirm no other first-run screen
  (onboarding, theme) stops a lead whose login was set up by
  `claude auth login` alone.
