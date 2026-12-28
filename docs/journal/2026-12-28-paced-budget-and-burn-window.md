---
status: shipped
opened: 2026-12-28
updated: 2026-12-28
task: AB-3628
branch: task/ab-3628
prs: []
---
# Pace the automatic share across the week, with a burn window

## Goal

AB-2514 (`docs/journal/2026-12-27-automatic-work-budget.md`, PR #285)
paused automatic work at a flat share of the subscription's weekly quota.
That fails two ways (AB-3628, split out of AB-3041 by the owner on
2026-12-28): nothing paces spend within the week, so on 2026-12-27
automatic work took the account to about 57% in the first days; and
nothing spends the remainder, which is lost at `resets_at`. This entry
extends AB-2514's budget for one subscription; AB-3041 keeps the routing
across subscriptions and the API-credit arm.

## What shipped

`crates/autobahn-client`:

- `config.rs`: `pacing` (`"linear"` default, or `"none"`),
  `burn_window_hours` (default 12, 0 disables, refused outside 0..168) and
  `burn_share` (default 1.0, refused outside 0..1) on
  `[subscriptions.<name>]`.
- `budget.rs`: `allowance(sub, resets_at, now)`, a pure function of the
  clock: the window is the week ending at `resets_at`; linear pacing allows
  `automatic_share` × the elapsed fraction; within `burn_window_hours` of
  the reset (inclusive) the allowance is `max(burn_share, paced)`.
  `Standing::Spent` became `Standing::Over { case, message }` with `case`
  one of `Paced`, `Spent`, `Burn`, each with its own message; `Under`
  carries the `Allowance` (phase, allowed share, when the burn window
  opens).
- `leads/mod.rs`: `BudgetState` gained `Paced`, `Burn` (window open, under
  it) and `BurnSpent`; `record_budget` maps a standing to its notice and is
  shared by the leads loop and `dispatch`. Entering a state clears the
  others; within one the `since_ms` holds.
- `leads/cli.rs`: `budget_text`, the `leads list`/`leads check` line, states
  the paced limit and elapsed share, when the burn window opens, or that it
  is open.

Docs: docs/design.md "The automatic-work budget (AB-2514)", README.md
beside AB-2514's keys, CHANGELOG.md.

## Decisions

- **The burn window only lifts.** The allowance in it is the larger of
  `burn_share` and the paced allowance, so a `burn_share` below the share
  never tightens the last hours (the task: "the burn window only lifts the
  limit").
- **Burn window and pacing are separate keys.** `pacing = "none"` makes
  the accrual flat; the burn window still opens unless
  `burn_window_hours = 0`. The two together are AB-2514's behaviour, which
  is what `under_at_and_over_the_share` now tests. Reopen if the owner
  wants `"none"` to imply no burn window.
- **A stale reading is unknown in both pacing modes.** AB-2514 counted a
  reading whose `resets_at` passed as a fresh, unspent window. Under
  linear pacing that guess pauses (the new window's allowance starts at 0)
  or, read the other way, leaves a burn window open past its reset. The
  task says to treat it as unreadable; this applies to `"none"` too, and
  the only change there is a `budget-<name>-unknown` notice where AB-2514
  showed nothing; both fail open
  (`a_reading_past_its_reset_is_unknown_and_never_a_burn_window`,
  `the_budget_frees_at_the_weekly_reset`).
- **No `resets_at`, no pacing.** Without a reset time there is nothing to
  pace against or burn toward, so the flat share applies (`Phase::Flat`).
- **Clock skew clamps.** The window length is a constant, so the division
  never fails; a reset more than a week away (a clock behind the
  provider's) gives an elapsed fraction of 0, not a negative one
  (`the_allowance_accrues_linearly_over_the_window`).
- **The comparison stays `used >= allowed`.** At the exact start of a
  window the allowance is 0 and any reading pauses; it lasts until pace
  passes the usage. Attended use counts as well, which pauses automatic
  work when attended use alone is ahead of pace (accepted in the task: it
  protects the same reserve).
- **The burn window's own notice.** Under the burn window nothing is
  paused, but it gets a notice (`budget-<name>-burn`) so a late-week burst
  is explicable and its opening notifies once. A dispatch under it carries
  no warning: warnings stay for over-budget jobs. The reset ends it: the
  next reading either clears all notices (under the new pace) or raises
  the paced one (`the_burn_window_notice_comes_once_and_the_reset_ends_it`).
- **Share 0 and 1 unchanged.** 0 still pauses with no read (the burn
  window cannot lift it) and 1 is still unlimited.
- **A budget notice expires at its window's reset** (review of the first
  attempt). `dispatch` writes notices for any subscription, but only the
  `[leads]` subscription is re-evaluated each round, so a burn notice
  written an hour before the reset said automatic work may use 100% long
  after it. The notice now carries `expires_ms` (the reading's
  `resets_at`), and `current_notices` drops and removes an expired one
  with no new evaluation
  (`an_expired_budget_notice_is_dropped_without_a_new_evaluation`), at
  both consumers (`notices::collect` and `leads list`:
  `an_expired_budget_notice_is_not_collected`,
  `the_leads_listing_drops_an_expired_notice`). An expired file also lends
  nothing to the next window: a new notice of the same kind gets a
  `since_ms` of its own
  (`an_expired_notice_does_not_keep_its_key_into_the_next_window`). Old
  notice files have no expiry and behave as before.
- **The dispatch warning names what the job draws on** (review). Ahead of
  pace the share is not spent, so the old suffix "draws on the share
  reserved for interactive use" was wrong there; the paced case now says
  the job "spends the automatic share ahead of its pace". The burn-over
  message says "allowance", not "share": the limit there is
  `max(burn_share, paced)`, which may be the paced value.

## Known limits

- A fetch failure reuses the window's last reading while the allowance
  keeps accruing, so a cached "over" can become "under" (and the burn
  window can open) with no new data. That is the fail-open policy; the
  log names the cached reading. Reopen if an outage ever lets automatic
  work eat the reserve.
- Automatic work holding near the pace line crosses it repeatedly (pause,
  accrue, launch); each crossing is a real transition and notifies.
  Reopen with a hysteresis margin if that proves noisy.
- A notice for a subscription only `dispatch` evaluates can be out of
  date within its window (a paced notice holding after usage fell back
  under pace): nothing re-evaluates it until the next dispatch, the next
  leads round, or its expiry at the reset.

## Ruled out

- Pacing on tracker-attributed tokens: the task requires the provider's
  percentage, as AB-2514 does.
- Generating work to fill the burn window: the `[leads]` service's or an
  attended session's business, not the budget's (the task).

## Verification

- `cargo test --locked -p autobahn-client`: passes. New tests:
  `budget.rs` `the_allowance_accrues_linearly_over_the_window`,
  `the_same_usage_is_over_pace_early_and_under_it_later`,
  `the_burn_window_opens_before_the_reset_and_pacing_returns_after`,
  `burn_window_hours_zero_disables_the_burn_window`,
  `a_reading_past_its_reset_is_unknown_and_never_a_burn_window`,
  `the_burn_window_never_lowers_the_paced_allowance` (review);
  the notice-expiry tests under Decisions (review);
  `leads/tests.rs` `the_paced_notice_comes_once_per_transition`,
  `the_burn_window_notice_comes_once_and_the_reset_ends_it`,
  `the_budget_line_states_the_taper_and_the_burn_window`; `config.rs`
  `subscription_pacing_keys_parse_with_defaults`; and `tests/dispatch.rs`
  `a_subscription_dispatch_over_the_automatic_share_warns_and_proceeds`
  extended to the paced and burn-window warnings.
- Each guard was mutated by hand and a test failed: the elapsed clamp, the
  linear accrual, the inclusive burn boundary, the stale-reading check,
  `pacing = "none"`, the `burn_share` lift, `burn_window_hours`, the
  paced-versus-spent split, the notice's kept `since_ms`, the clearing of
  other states and the burn notice.
- `.autobahn/pre-handoff`: clean.

## Left to do

- AB-3041: several subscriptions, routing by reset time, and the
  API-credit arm, generalizing `allowance`.
