---
status: shipped
opened: 2026-12-29
updated: 2026-12-29
task: AB-3709
branch: task/ab-3709
prs: []
---
# Lead preflight: Claude Code's first-run prompts, and an unknown prompt asks the owner at once

## Goal

Follow-up to `docs/journal/2026-12-28-lead-launch-preflight.md` (AB-3647).
On 2026-12-28 a freshly launched unattended lead on the owner's MacBook sat
at "Claude in Chrome extension detected" until the convert timeout counted
it as a death: the same class as the trust dialog, a prompt only the first
session on a profile sees. Wanted: seed that answer, inventory the other
first-run prompts and seed or pin each, and fail loudly on a prompt the
preflight does not know, or document the 3-deaths backstop.

## What shipped

`crates/autobahn-client`:

- `src/leads/preflight.rs`: `FIRST_RUN_KEYS` (key, value seeded, whether
  the other boolean also settles it, the prompt) and `first_run`, which
  seeds the missing keys in the global config the trust record lives in;
  `Outcome.first_run`, a line in `leads check`. `read_config` is shared
  with `trust`. `stopped_at_prompt` tells a Claude Code selection dialog
  from the lead's own prompt by the dialog footers on the last 12 lines.
- `src/leads/mod.rs`: at the convert timeout the loop reads the screen;
  at a dialog the kill reason says so and `Ended.prompt` is set; `finish`
  then sets `Deaths.at_prompt` and the count to `MAX_DEATHS`, and
  `ask_keeps_dying` asks under the title "automatic lead for KEY stopped
  at a prompt the preflight does not know", recommending reset after the
  prompt is answered by hand.
- `src/leads/state.rs`: `Ended.prompt`, `Deaths.at_prompt` (both default
  false and left out of the file when false, so old records read).

Docs: `docs/design.md` "First-run prompts" (the inventory, the keys, what
is not seeded, the backstop); README "Automatic lead sessions"; CHANGELOG.

## Method: finding a first-run key

All on Claude Code 2.1.358 (`claude --version`) on the Linux machine this
was built on, with the service's own tmux untouched (a socket under
`/tmp`), never with the real login:

1. `CLAUDE_CONFIG_DIR=<empty dir under /tmp> claude` in a tmux session,
   `tmux capture-pane -p` to see the screen, `send-keys Enter` to answer.
2. After each answer, diff the profile's `.claude.json` with a copy from
   before, printing key names, booleans and short strings only, never
   `oauthAccount`, `userID` or `machineID`.
3. Seed the key found in a new empty profile and start again: no prompt.

The Chrome dialog needs three conditions, met in the throwaway profile
with: a fake `HOME` holding
`.config/google-chrome/Default/Extensions/fcoeoabgfenejglbffodgkkbkcdhcgfn/1.0.0_0/manifest.json`
(the CLI then wrote `cachedChromeExtensionInstalled: true`); a
`.credentials.json` with a made-up token and `subscriptionType: "max"` (the
banner said "Claude Max"); and `cachedGrowthBookFeatures` and
`cachedFeatureFlags` holding `tengu_chrome_auto_enable: true`, the flag the
owner's real profile has cached (key and boolean read). Without the flag
there was no dialog; with all three it showed, word for word as on the
MacBook. The made-up token fails its refresh, after which the CLI reports
"Login expired": rewrite the credentials file before each run.

## Decisions

- `claudeInChromeDefaultEnabled: false` settles the Chrome dialog. The
  diff before and after "No, keep browser tools off" was that key (absent
  to false), `numStartups` and the project's session stats. With the key
  removed the dialog came back (positive control); with it seeded to false
  in the same profile it did not. The binary's own description of the
  /chrome dialog calls it 'The "Enabled by default" setting
  (claudeInChromeDefaultEnabled in the global config)'.
- An owner's `claudeInChromeDefaultEnabled: true` is kept: it is the "Yes,
  use my browser" answer, and with it set the dialog does not show either.
- `hasCompletedOnboarding: true` settles the theme picker. A fresh profile
  starts at it; with only that key (and the trust record) seeded the
  session went straight to its prompt, and with only `theme` seeded the
  picker still showed. A false value is rewritten, since it shows the
  picker. `lastOnboardingVersion` is not needed.
- Seeding, not `--no-chrome`. `claude --help` lists `--no-chrome` ("Turn
  off Claude in Chrome") and a launch with it showed no dialog either, but
  appending it to every lead command would override an owner who turned
  browser tools on, and the seed is the CLI's own record of the answer, as
  the trust record is. Reopen if a CLI version stops honouring the key.
- An unknown prompt is detected by the screen, not by the CLI version. A
  version check against `CHECKED_CLI_VERSION` would block or warn on every
  update whether or not it added a prompt. The screen at the convert
  timeout is direct evidence; the footers matched are those of the four
  dialogs captured (theme, trust, Chrome, login method). A false positive
  only brings the owner question forward.
- A prompt death counts as all 3 deaths: a relaunch meets the same dialog,
  so two more launches only spend 2 × 3 minutes and quota for nothing.

## Ruled out

- Seeding the bypass-permissions warning, the custom API key approval,
  project `.mcp.json` server approvals and account notices (consumer
  terms): each is the owner's security or account decision, and none was
  raised by the default lead command in the throwaway profile. Listed in
  docs/design.md with their keys, as named in the binary. Reopen if a lead
  dies at one.
- Reading the CLI's code for the prompt's condition: the 2.1.358 binary
  keeps its strings in pools apart from the logic, so the answer came from
  running it.

## Verification

`cargo test --locked -p autobahn-client`: passes. Each guard was removed
once and its test failed:

- the Chrome key left out of `FIRST_RUN_KEYS`:
  `a_fresh_profile_gets_the_first_run_answers_and_the_trust_record`,
  `an_unrecognized_first_run_key_fails_without_writing` and
  `the_preflight_seeds_repo_trust_before_the_launch` fail;
- no count raise on a prompt death:
  `a_lead_stopped_at_an_unknown_prompt_asks_the_owner_after_one_death`
  fails;
- "enter to confirm" dropped from the marks:
  `a_first_run_dialog_is_told_from_the_leads_own_prompt` and the prompt
  death test fail.

`a_session_that_never_claims_the_lease_is_killed_as_died_after_3_minutes`
is the control: a screen with no dialog is one death, as before.

Not shown: the prompts a profile meets after a real `claude auth login`
(the throwaway profile never had a real login).

## Checked on the MacBook 2026-12-29 (AB-3737)

The lead profile `/Users/brian/.claude-brian`, which has a real login.
The client service was started 2026-12-28 17:34:39 PST from a binary
built five minutes after 7e72d591 merged.

- `autobahn-client leads check` printed, for each of the two projects
  the machine leads, `first-run prompts: ok (hasCompletedOnboarding,
  claudeInChromeDefaultEnabled settled in
  /Users/brian/.claude-brian/.claude.json)`.
- `leads list` showed one project at 4 of 6 launches for the day, the
  previous session `ended clean` at 07:21Z, and a session the service
  started at 08:04:32Z. At 08:09Z, past the 3-minute claim deadline, that
  session was alive and its screen showed it calling tools, with no
  dialog.
- Not shown: seeding on a profile with a real login. The keys were
  already settled when checked, and `ok` does not say whether the client
  seeded them or the owner answered the dialogs. `leads check` never
  seeds and never prints `seeded`; only the leads loop's preflight seeds,
  and it reports `<KEY>: seeded ...`.

## Left to do

- Seeding on a profile with a real login is unobserved. The first launch
  on a new lead profile on macOS shows it: the leads loop's line for that
  round reads `<KEY>: seeded hasCompletedOnboarding = true,
  claudeInChromeDefaultEnabled = false in <profile>/.claude.json`
  (`leads/mod.rs`, the `State::Seeded` branch).
