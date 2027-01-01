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
refreshes it)", and with the usage unknown the leads loop launched no
unattended lead. No session refreshed the file, since the CLI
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
  file alone decides, and its messages are those of before the change,
  whole: `the token in the credentials file F expired at T (an interactive
  session refreshes it)`, and the plain error for a garbled file or one
  with no token. `token_in` reports an expired token as the `Expired`
  error type, so `token_for` can add the advice that fits the sources.
- The item is read beside an existing file only when the file is named
  `.credentials.json` or `keychain_service` is set; a configured file of
  another name may be another account's login, so it alone decides, with
  the Linux messages (round 2's review reproduced the default item winning
  over such a file).
- The keychain lookup: `fetch` runs `token_for` on `spawn_blocking`, and
  `macos_keychain` runs `security` through `output_within`, which kills
  and reaps it after `KEYCHAIN_TIMEOUT` (8 s) and returns an error, also
  when the program exited but something it started holds its output open.
  Until then it holds up what waits for the read: a round of the leads
  loop, `leads`, `leads check`, or the dispatch of a job billed to a
  subscription. The Stop hook (`autobahn-client notices`) reads no budget.
  A failed lookup beside a live file serves the file and is logged at warn
  once per service until a lookup works again (`LOOKUP_WARNED`). A failed
  lookup's error says the item "could not be read", not that it holds no
  unexpired token, and gives no refresh advice.
- A 401's advice (`refused_advice`) follows the source: the Linux text for
  a file with no keychain; for a file on macOS, that the CLI may keep its
  login in the keychain item and the file is then stale; for the item,
  that an interactive session in the profile refreshes it.
- `leads/preflight.rs`: `credentials` with `env.keychain` (macOS) reports
  a present file that would fail (expired, no token, garbled, no
  `claudeAiOauth`, unreadable) or warn (within `credentials_warn_hours`)
  as `Unchecked`, with "on macOS the CLI may keep its login in the
  keychain instead, which this check does not read; if so the file is
  stale and can be removed". `Unchecked` blocks no launch and raises no
  owner task (`leads/mod.rs` builds the tasks from `Fail` and `Warn`
  only). Every line about a present file on macOS carries the note; off
  macOS every state and text is unchanged.
- Docs: README.md (budget section and its example), `docs/design.md` (the
  preflight's credentials item and the budget's credentials paragraph),
  `config.rs` (`credentials`, `keychain_service`).
- Tests in `budget.rs` (`mod file_and_keychain`) for every branch of the
  choice (incident, reverse, both live, tie, no expiry, boundary, both
  expired, unreadable file, garbled file, failed lookup, another name,
  Linux strings whole, 401 advice in the helper and through `Budget` with
  a loopback server, a failing lookup logged once until one works, the
  bounded runner with a slow `sleep` and with one that holds the output
  open);
  in `preflight.rs` the three failing files and the warning, each with
  `keychain` true and false, and the note on the Ok lines.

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
- **Bound the lookup rather than read the item only when the file is
  stale.** Reading both every time is what "the later expiry" needs, but
  it puts a `security` call on every uncached read, and a keychain dialog
  would block it. The lookup is stopped at 8 s (between the 5 and 10 s the
  lead asked for) and runs off the async runtime; a live file still
  serves. Reopen if a Mac shows `security` prompting on every read.
- **`leads check`'s credentials line keeps reading only the file, and on
  macOS does not block on it.** It answers a different question from the
  budget: whether the login lasts (the refresh token's expiry), as a
  launch gate, while the budget needs a live access token now. Reading the
  keychain there was ruled out in `2026-12-28-lead-launch-preflight.md`
  (it reads the credential item, more than expiry metadata). So the two
  can name different sources; on macOS the line says the keychain is not
  read, and the budget line names its source (`leads/cli.rs`
  `budget_text`). Since the check cannot know whether a present file is
  in use on macOS, a file that would fail or warn is reported as not
  checked, so a stale file blocks no launch and raises no owner task.
- **The cost of not blocking, accepted by the lead.** A Mac whose only
  login is an expired file is no longer stopped by the preflight. The
  budget read stops it only when a `[leads]` subscription with
  `automatic_share` below 1 is set and the service holds no reading of the
  current weekly window; otherwise the lead launches and fails to sign in,
  and the death backoff and owner question apply. (`Budget::reading` keeps
  serving the last reading of the window when a read fails, and
  `route_for` in `leads/mod.rs` launches with no budget read when no
  subscription is configured.) Accepted because blocking on a stale file
  stopped every automatic lead on a Mac with a valid login, and the client
  cannot tell the two apart reliably: the file looks the same in both, and
  a keychain lookup can fail or look under another item's name. Reopen if
  a Mac is seen launching leads on an expired login, or if the CLI gains a
  way to report its login state without its credentials being read.

## Ruled out

- Refreshing the token from the client: out of scope for the task, and
  the CLI owns the refresh.
- Removing or renaming the stale file from the client: the file is the
  CLI's, and what wrote it is not known.

## Verification

Round 1 (commit eab38b5e): on the old `token_for` the new tests failed 4
of 6 (expired file beside a live item, both live, both expired, expired
file with no item).

Round 3: `cargo test --locked -p autobahn-client --lib -- budget
preflight` passed 100 of 100. With ten rules undone at once (a tie to the
file; the item read beside any file; no advice on the Linux expired
message; a failed lookup beside a live file an error; `exp < now` for
`exp <= now`; the Linux 401 advice for a macOS file; an unreadable file
read as missing; no error at the time limit; `Fail` for the macOS stale
preflight line), ten tests failed: every one aimed at a rule but
`the_expiry_boundary`, which the other source masked; it was strengthened
and then failed alone with `exp < now`. Not run on a Mac: the keychain is
a fake in every test.

Round 4, after the second review, each fix undone alone: with
`refused_advice(&source, false)` in `fetch`,
`a_refused_file_token_gives_the_platforms_advice` failed; with the output
waited for without a limit,
`output_held_open_after_the_exit_is_waited_for_only_to_the_limit` failed;
with the warning removed, with it logged every time, and with
`lookup_recovered` doing nothing,
`a_failing_lookup_is_logged_once_until_one_works` failed.

## Left to do

Checkable only on a Mac:

- What writes `.credentials.json` on a macOS profile whose login is in the
  keychain (the task report ties it to a `/login`), and whether `claude
  auth login` rewrites or removes a stale one.
- Whether `security find-generic-password` prompts or hangs with a locked
  keychain; if it does, every read beside a live file waits the 8 s.
