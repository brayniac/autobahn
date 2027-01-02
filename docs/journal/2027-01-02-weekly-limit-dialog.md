---
status: shipped
opened: 2027-01-02
updated: 2027-01-02
task: AB-6546
branch: task/ab-6546
prs: []
---

# Graceful handling of Claude Code's weekly-limit dialog

## Context

On 2027-01-02 two automatic leads hit Claude Code's weekly-limit interactive
dialog and were halted as unknown prompts (`AB-6332` on Linux and
`FERALLM-2475` on macOS).

Two gaps caused this:

1. `AB-6332` ran on a client at `0.1.36`, before `AB-4996` (PR #379,
   `2f4d0606`). Its screen included the `⎿` banner line with a no-break space,
   which `preflight::usage_limit_banner` already matches in `main`.
2. `FERALLM-2475` captured a 40-line screen where the `⎿` banner line had
   already scrolled off, leaving only the interactive menu:

```text
  What do you want to do?

  ❯ 1. Stop and wait for limit to reset
    2. Wait here, then continue automatically at Jan 7 at 12am
    3. Switch to usage credits

  enter to confirm · esc to cancel
```

Even with `AB-4996`, a menu-only pane still fell through to
`stopped_at_prompt` and halted the lead. In addition, `AB-4996` waited for the
full convert timeout before checking the pane, and backed off for at most
4 hours even when the dialog named a reset days away.

## What changed

- `crates/autobahn-client/src/leads/preflight.rs`:
  - `usage_limit_banner` now falls back to `usage_limit_menu` when neither the
    `⎿` reply line nor the `⚠`/`∷` status line is in the 20-line tail. It
    requires both numbered choices ("Stop and wait for limit to reset" and
    "Switch to usage credits") in the tail, and returns the "Wait here, then
    continue automatically at ..." line when present so the notice and parser
    see its timestamp.
  - Added `usage_limit_reset_ms(text, now_ms)` to parse dated resets such as
    `resets Jan 7, 8am (UTC)`, `resets Jan 7, 2027, 8:30pm (UTC)`, and
    `continue automatically at Jan 7 at 12am`. Time-only resets return `None`
    and stay on the regular `limit_count` backoff. Values outside
    `(now_ms, now_ms + 8 days]` are ignored.
- `crates/autobahn-client/src/leads/state.rs`: added optional
  `Ended.limit_reset_ms` (`serde(default)`).
- `crates/autobahn-client/src/leads/mod.rs`:
  - `KilledAt::Limit` now carries `Option<i64>` for the parsed reset time.
  - While waiting for the launch reservation to convert into a lease, the loop
    checks `usage_limit_banner` on every poll and kills the session immediately
    instead of holding the tmux slot until `convert_ms`.
  - In `finish`, a dated `limit_reset_ms` extends `deaths.next_ms` only when
    the account is not known to be unspent (`unspent` is `None`), so a false
    banner on an unspent account still reaches the keeps-dying halt on the
    `AB-4996` schedule.
- `crates/autobahn-client/src/leads/tests.rs`: added tests for the exact
  `AB-6332` screen, the `FERALLM-2475` menu-only screen, reset-time parsing
  (including year rollover and time-only rejection), and early kill with
  reset-time backoff.
- `docs/design.md`: updated "First-run prompts" for the menu fallback, early
  detection and dated reset backoff.

## Ruled out

- Auto-selecting option 3 ("Switch to usage credits") or option 2 ("Wait
  here"): option 3 spends outside the subscription quota policy, and option 2
  holds a tmux slot idle for days. Reopen condition: owner changes quota or
  slot policy.
- Applying parsed time-only resets (`resets 8am (UTC)`): a time-only reset can
  be up to 24 hours away and would break `AB-4996`'s 7.5-hour false-banner
  bound. Reopen condition: if 5-hour window incidents show repeated churn at
  the 4-hour backoff.

## Verification

- `TMPDIR=/tmp cargo test --locked -p autobahn-client --lib -- leads::`:
  237 passed, 0 failed.

## Left to do

- Install a client build with `AB-4996` and `AB-6546` on `delta` and
  `macbook.localdomain`, then reset `AB-6332` and `FERALLM-2475`.
