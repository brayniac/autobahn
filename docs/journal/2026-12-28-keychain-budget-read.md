---
status: shipped
opened: 2026-12-28
updated: 2026-12-29
task: AB-3693
branch: task/ab-3693
prs: []
---
# The budget reads a macOS keychain login, and an unknown budget launches no unattended lead

## Goal

AB-2514's budget (`docs/journal/2026-12-27-automatic-work-budget.md`)
reads the account's weekly usage with the OAuth token in
`<profile>/.credentials.json`. On the first macOS lead client (found
2026-12-28, AB-3693) Claude Code keeps its login in the keychain and
writes no file, so `leads check` reported "subscription anthropic's weekly
usage could not be read: reading .../.credentials.json: No such file or
directory (os error 2); automatic work is not paused". The budget failed
open, so `automatic_share` was not enforced for that client's unattended
leads.

## What shipped

`crates/autobahn-client`:

- `budget.rs`: `token_for` reads the credentials file; when it does not
  exist and a keychain is present, it looks up the keychain item of the
  profile (`keychain_service`). The keychain is `KeychainFn`, a function
  from a service name to the item's text: on macOS `macos_keychain`, which
  runs `/usr/bin/security find-generic-password -s <service> -w` (exit 44
  is "no item"), and `None` elsewhere (`#[cfg(target_os = "macos")]`), so a
  Linux client errors as before. `Budget::with_keychain` takes a fake.
  The item has the file's shape (`claudeAiOauth.accessToken`), so
  `token_in` parses both. Errors name the source, never the text.
- `Reading`, `Standing::Under` and `Standing::Over` carry
  `source: Option<Source>`, `File(path)` or `Keychain { service }`.
- `config.rs`: `[subscriptions.<name>] keychain_service` overrides the
  service name.
- `leads/mod.rs`: `Standing::Unknown` stops the leads loop's launches (it
  goes into `over_budget`, like `Over`), and its notice states the rule
  (`UNKNOWN_RULE`).
- `dispatch.rs`: a dispatch on an unknown budget carries a warning naming
  the cause and runs.
- `leads/cli.rs`: `leads list` and `leads check` print one budget line per
  `[subscriptions]` entry, the `[leads]` one first, each naming its source.

Docs: docs/design.md "The automatic-work budget", README.md, CHANGELOG.md.

Verification: `cargo test --locked -p autobahn-client` passed on Linux
(498 unit tests, the integration suites). The macOS function was compiled
on its own in a scratch crate on Linux (no Darwin target installed). It
was first observed running on a Mac under AB-3737; see "Checked on the
MacBook 2026-12-29 (AB-3737)".

## Decisions

- **Look up the keychain when the file is absent, rather than a
  `credentials = "keychain"` mode.** The MacBook's config needs no change,
  and a Linux client keeps today's behaviour. Only `NotFound` falls back;
  a file that exists but cannot be read or parsed is an error, so a broken
  file is not hidden by a stale keychain item. `keychain_service` covers
  a name the rule gets wrong. Reopen if Claude Code writes the file and
  the keychain both and they disagree.
- **The service name rule.** `Claude Code-credentials` for the default
  profile; for a `CLAUDE_CONFIG_DIR` profile `-` and the first 8 hex
  digits of the SHA-256 of the directory string are appended. This is
  Claude Code's naming as recalled when this was written; it was not found
  in the installed binary (a search of the bundled script found the
  `find-generic-password` call and the `Claude Code-device-keys` service,
  not the credentials name's construction). AB-3737 checked the rule on a
  Mac on 2026-12-29: the suffixed name held for one `CLAUDE_CONFIG_DIR`
  profile, and the unsuffixed default is inferred from the item names.
  See "Checked on the MacBook 2026-12-29 (AB-3737)".
  A configured `credentials` file names its profile by its directory; a
  file in `~/.claude` is the default profile. Reopen if the macOS client's
  `leads check` reports "the macOS keychain has no item": list the names
  with `security dump-keychain` (no `-d`) and set `keychain_service`, or
  fix the rule.
- **`security` without `-a`.** Claude Code's item is per user; matching
  any account avoids guessing whether it records `$USER`. Reopen if two
  items share a service name.
- **The lookup is synchronous** inside the async fetch: `security`
  returns in milliseconds, and `leads check` runs on a current-thread
  runtime where `block_in_place` would panic.
- **Fail closed for the leads loop, open for dispatch.** With the usage
  unknown (unreadable, or a reading past its reset), the loop launches no
  unattended lead on the `[leads]` subscription, the way an unsandboxed
  lead is refused (AB-2513); the notice says so. AB-2514 failed open on the
  ground that the daily session and concurrency caps bound spend, but on a
  client that can never read the usage that leaves the share unenforced
  for good. A dispatch warns and proceeds: someone or a running lead asked
  for it, and an over-budget dispatch already warns and proceeds. This
  applies to any `[subscriptions]` entry with an `automatic_share` between
  0 and 1, set or defaulted: an entry is the owner adopting the budget.
  The cost is that a usage-endpoint outage with no cached reading of the
  current window stops new lead launches until a read succeeds. Reopen if
  outages make that common.
- **Stale readings count as unknown here too.** At the weekly reset the
  cache entry stops being current and the next round refetches, so the
  rollover frees the budget as soon as the provider serves the new window;
  `the_budget_frees_at_the_weekly_reset` now checks that.

## Ruled out

- Searching the installed Claude Code binary for the service name's
  construction: the grep over a 326 MB single-file binary ran past two
  minutes and the narrower patterns found nothing. Not a dead end, only
  not done.
- Refusing an unattended lead's `dispatch` on an unknown budget: an
  over-budget one warns, and the lead was launched under a known budget;
  making the two differ was not asked for.

## Checked on the MacBook 2026-12-29 (AB-3737)

macOS 27.3 on aarch64, Claude Code 2.1.358 (`claude --version`). The
installed client was built 2026-12-28 17:34 PST, five minutes after
7e72d591 merged, and contains that commit's `first-run prompts` string.
The client service was started from it at 17:34:39 PST. client.toml has
no `keychain_service` and no `credentials` key.

- Measured, one run: `autobahn-client leads check` with
  `CLAUDE_CONFIG_DIR=/Users/brian/.claude-brian` printed a weekly usage
  figure and ended the budget line `read with the token from the macOS
  keychain item "Claude Code-credentials-86710591"`. So `macos_keychain`
  compiles and runs on Darwin.
- Measured: `86710591` is the first 8 hex digits of the SHA-256 of the
  exact string `/Users/brian/.claude-brian`. The same string with a
  trailing `/` gives `01b7b171`, which no item has.
- Measured: `security dump-keychain` without `-d` lists nine services
  starting `Claude Code`: `Claude Code-credentials`, seven
  `Claude Code-credentials-<8 hex>`, and `Claude Code-write-check`. Six
  of the seven suffixes are the hashes of the paths of profile
  directories in the owner's home, among them `/Users/brian/.claude`
  (`dd7710dc`); the seventh (`f3bd2bea`) matches none of the eight paths
  tried.
- Inferred from those names: the default profile is unsuffixed when
  `CLAUDE_CONFIG_DIR` is unset, and suffixed like any other when the
  variable holds the default directory's absolute path.
  `keychain_service()` does the same when `credentials` is unset: it
  hashes whatever non-empty `CLAUDE_CONFIG_DIR` holds. With `credentials`
  set to a file in `~/.claude` it looks up the unsuffixed name, whatever
  the variable holds. Which session wrote each item was not observed.

## Left to do

Nothing.
