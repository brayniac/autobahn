---
status: shipped
opened: 2027-01-01
updated: 2027-01-01
task: AB-5862
branch: task/ab-5862
prs: []
---
# An expired credentials file no longer hides a live macOS keychain login

## Goal

AB-3693 (`2026-12-28-keychain-budget-read.md`) made the budget read the
macOS keychain item when a profile has no `.credentials.json`. On
2026-12-31 a macOS client (reporting 0.1.36) had a logged-in profile whose
keychain item had been refreshed that day and which also held a
`.credentials.json` written about 31 hours earlier, its access token
expired 23 hours earlier. `token_for` in
`crates/autobahn-client/src/budget.rs` read the file because it existed,
so every project on the subscription got "weekly usage could not be read:
the token in the credentials file ... expired ... (an interactive session
refreshes it)", and with the usage unknown the leads loop and the Stop hook
launched no unattended lead. No session refreshed the file, since the CLI
keeps its login in the keychain on macOS. Renaming the file fixed it at
once. What wrote the file is not known (from the task report: it appeared
at a `/login` on that profile).

## What shipped

`crates/autobahn-client`:

- `budget.rs`: `token_for`, when a keychain is present (macOS), reads the
  file and the profile's keychain item and uses the one whose access token
  is live, the later `expiresAt` when both are. A token with no `expiresAt`
  counts as the earliest live one; a tie goes to the item. A file that
  exists but cannot be read is still an error. When neither is live the
  error names both sources and their expiries. With no keychain (Linux) the
  file alone decides, and its expired error keeps "(an interactive session
  refreshes it)". `token_in` returns the expiry with the token and no
  longer carries the refresh advice itself; `token_for` adds the advice
  that fits the sources it read. An expired file beside a live item is
  logged at info ("the file is stale and can be removed").
- `leads/preflight.rs`: `credentials`, on macOS with a file present, ends
  its line with "on macOS the CLI may keep its login in the keychain
  instead, which this check does not read (the budget line names the
  source its token came from)".
- Tests in `budget.rs` (`mod file_and_keychain`): expired file and live
  item gives the item's token and `Source::Keychain`; a live file beside
  an expired, garbled or missing item gives the file; both live, the later
  expiry; both expired, an error naming both without "an interactive
  session refreshes it"; an expired file with no item; no keychain. The
  existing `a_live_file_serves_and_a_missing_item_says_where_it_looked`
  (renamed from `the_file_wins_...`) now expects the keychain to be asked.
  `an_env_token_or_the_keychain_is_not_checked` in `preflight.rs` checks
  the note.

## Decisions

- **Read both on macOS, every time, rather than only when the file's
  token is expired.** The task asks for the later expiry when both are
  live, which needs both read. The lookup is one `security` call
  (milliseconds, per AB-3693's entry) per uncached read. Reopen if the
  lookup prompts or slows a client.
- **A file that cannot be read still errors, but one that does not parse
  falls to the item.** An I/O error other than not-found is the owner's to
  fix, as AB-3693 decided. A garbled or expired file beside a live item is
  exactly the stale case, and AB-3693's concern (a broken file hidden by a
  stale item) does not arise when the item is chosen only while live.
- **`leads check`'s credentials line keeps reading only the file.** It
  answers a different question from the budget: whether the login lasts
  (the refresh token's expiry), as a launch gate, while the budget needs a
  live access token now. Reading the keychain there was ruled out in
  `2026-12-28-lead-launch-preflight.md` (it reads the credential item,
  more than expiry metadata). So the two can name different sources; the
  line now says on macOS that the keychain is not read, and the budget
  line names its source (`leads/cli.rs` `budget_text`). Reopen if a stale
  file's expired refresh token blocks launches on a Mac whose keychain
  login is live: the check's `Fail` on macOS would then need the item, or
  a downgrade to a warning.

## Ruled out

- Refreshing the token from the client: out of scope for the task, and
  the CLI owns the refresh.
- Removing or renaming the stale file from the client: the file is the
  CLI's, and what wrote it is not known.

## Verification

On Linux, `cargo test -p autobahn-client --lib file_and_keychain` on the
old `token_for` with the new tests: 4 of 6 failed (expired file beside a
live item, both live, both expired, expired file with no item); the
reverse case and the no-keychain case passed, as they should. With the
change, `cargo test -p autobahn-client`: the library's 707 passed and
`tests/complete.rs` 26; in `tests/dispatch.rs` 3 of 217 failed under the
machine's load (`an_idle_worker_is_stopped_with_sigterm_and_its_work_committed`,
`extend_job_moves_the_deadline_up_to_the_cap`,
`gc_runs_no_filter_of_a_sandboxed_clone_outside_its_sandbox`) and passed
when rerun on their own. The other integration suites, run with
`--no-fail-fast` at a load average near 150, all passed except
`memory_delivery` (1, passed on rerun), `sandbox_run`
`exit_status_and_signals_pass_through` and 6 `supervisor` tests (5 of
them failed again alone). None of those tests reaches the budget or the
preflight. On the base commit 37180309 (same machine, same load), the
sandbox test and 4 of the 5 supervisor tests failed too, the fifth
passed, so those failures are the machine's. Not run on a Mac: the
keychain is a fake in every test.

## Left to do

- Find what writes `.credentials.json` on a macOS profile whose login is in
  the keychain (the task report ties it to a `/login`).
