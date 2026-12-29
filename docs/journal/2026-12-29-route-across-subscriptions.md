---
status: shipped
opened: 2026-12-29
updated: 2026-12-29
task: AB-3041
branch: task/ab-3041
prs: []
---
# Route automatic work across subscriptions, and the API-credit arm

## Goal

With several subscriptions configured (say two Anthropic accounts and an
Antigravity one), automatic work should burn the pool whose quota window
resets soonest — its remainder is use-it-or-lose-it — and prefer a pool
whose burn window is already open (AB-3041). AB-3126 confines a lead's
session tree to the subscription it was launched under, so the choice
happens at lead launch, not at dispatch (owner decision 2026-12-27). The
single-subscription pacing and burn window this generalizes is AB-3628
(`2026-12-28-paced-budget-and-burn-window.md`); the second pool kind, an
Anthropic account's monthly API credit, follows the AB-3275 reading
(`2026-12-28-api-credit-reading.md`).

## What shipped

`crates/autobahn-client`:

- `config.rs`: `[leads] subscriptions` (a list; the old singular
  `subscription` still parses and acts as a one-element list), and on
  `[subscriptions.<name>]`: `vendor` (default `"claude"`), `profile` (the
  login's config directory, expanded against the lead environment's home)
  and `profile_env` (default `CLAUDE_CONFIG_DIR` for vendor `"claude"`).
  The `[subscriptions.<name>.api_credit]` table: `grant_usd` and
  `cycle_day` (required; no API reports either, AB-3275), `admin_key_env`
  with `api_key_id` or `workspace_id` (the cost query's filter),
  `reserve_usd`, `burn_window_hours` (default 24), `poll_minutes` (30),
  `stale_minutes` (120), `cost_url` (https or loopback http) and
  `allow_over_credit`. The worker key `api_credit = "<name>"`, only on
  `billing = "api"` workers naming a subscription that has the table.
- `pools.rs`: `Pool` (one use-it-or-lose-it budget, built from a weekly
  `budget::Standing` or a monthly `credit::CreditStanding`) and
  `choose(&[Pool])`, a pure function: an open burn window beats every
  closed one, then the soonest reset, a pool with no known reset last, a
  tie keeps the owner's order; spent and unknown pools fall through, named
  in the returned reason; every pool spent is an error naming each.
- `credit.rs`: `cycle(cycle_day, now)` (month bounds at 00:00 UTC, 29-31
  clamping to short months; midnight starts the window early, which
  overcounts spend and stops the guard early — the safe side) and
  `CreditBudget`, which reads the cycle's spend from the Admin API cost
  endpoint (`anthropic-beta: analytics-usage-cost-2026-08-24`, cents as
  decimal strings, a paginated response refused rather than undercounted),
  caches it for `poll_minutes`, serves a stale cache for `stale_minutes`
  on a failed read, and then fails closed (`CreditStanding::Unknown`).
- `leads/mod.rs`: the round evaluates every `[leads]` subscription's
  standing, and `route_for` picks per vendor with `pools::choose`; the
  launch env carries `AUTOBAHN_LEAD_SUBSCRIPTION` and the profile variable,
  the preflight checks and seeds the routed profile, and the launch record
  (`state::Current.subscription_reason`) and the log line name the pool
  and the reason. With every pool of the vendor spent, nothing launches
  and each subscription keeps its own AB-3628 notice.
- `budget.rs`: the usage reading's OAuth token comes from the routed
  subscription's profile (its `credentials_file`), so two logins read two
  different quotas.
- `dispatch.rs`: the API-credit guard. A `billing = "api"` worker with
  `api_credit = "<name>"` is refused — before the claim, so the task is
  left as it was — while the pool's credit is exhausted (at or under
  `reserve_usd`) or unreadable. `allow_over_credit = true` proceeds; the
  override is logged (`tracing::warn!`) and is a warning on the job. This
  guard fails closed, unlike the weekly budget's warn-and-proceed
  (AB-2514/AB-3693): API billing past the credit charges real money.

- `leads/cli.rs`: the listing's session block names the pool and the
  reason (`under subscription <name> (<reason>)`), beside AB-3628's
  per-subscription budget lines.

Docs: docs/design.md "Routing automatic work across subscriptions
(AB-3041)", README.md beside the AB-3126 paragraph, CHANGELOG.md; this
entry.

## Decisions

- **Routing at lead launch, not dispatch** (owner decision 2026-12-27,
  superseding the task's earlier dispatch-time framing): AB-3126 confines
  a lead to its own subscription, so dispatch can only choose within the
  tree. Dispatch-time behaviour is unchanged: a task dispatched to a named
  worker runs on that worker (the weekly budget still only warns,
  `a_subscription_dispatch_over_the_automatic_share_warns_and_proceeds`),
  so a pinned worker is never rerouted — there is no rerouting mechanism
  at dispatch at all.
- **An open burn window beats a sooner reset**: the open window's
  remainder is lost at its reset while the sooner-resetting pool is still
  accruing, so the open one is burned first
  (`an_open_burn_window_beats_a_sooner_reset`).
- **The choice is a pure function and the reason is a string on the
  record**: `pools::choose` sees only the pools passed in, ties keep the
  owner's configured order, and the reason (including what fell through)
  goes to the launch log and `Current.subscription_reason`, so scorecards
  stay interpretable (`a_tie_keeps_the_owners_order`).
- **Vendors are independent**: `route_for` filters by the lead command's
  vendor, so a spent claude account never pauses an agy lead
  (`vendors_route_independently`). Rotation stays across the owner's own
  logins; nothing pools a subscription across users (the Antigravity
  terms note in the task).
- **The credit guard fails closed and the override is per pool**:
  exhausted and unreadable are both refused, because the fallback reading
  (grant minus measured spend, AB-3275) lags 4-24 h and an unguarded miss
  bills real money; `reserve_usd` covers the lag. `allow_over_credit`
  lives on the `api_credit` table, not globally, so overriding one
  account's guard does not loosen another's.
- **A lead is never launched on API billing**: credit pools do not enter
  `route_for`; they gate `billing = "api"` dispatches instead. A lead is
  an interactive-shaped session under a login; the credit is spent only
  through API keys (AB-3275), which is what workers use.

## Ruled out

- **Rerouting at dispatch across subscriptions**: AB-3126's confinement
  makes it impossible for a lead's tree, and the owner moved the choice to
  launch (2026-12-27). Reopen only if AB-3126's model changes.
- **Reading the credit balance from an API**: AB-3275 found no endpoint
  that reports the balance, the grant or the cycle date; the cost endpoint
  reports spend before credits. Hence configured `grant_usd`/`cycle_day`
  and measured spend. Reopen if the Admin API grows a credits endpoint.
- **Counting attributed tokens instead of the provider's percentage** for
  the weekly pools: unchanged from AB-2514/AB-3628 — the taper must not
  spend reserve the owner is using, so it reads the account's actual
  remaining quota.
- **Summing a paginated cost response page by page**: a missed page
  undercounts the spend and the guard must not undercount, so `has_more`
  is an error (`parse_cost_sums_cents_and_refuses_pagination`). Reopen
  with real pagination handling if one cycle's rows ever exceed a page.

## Known limits

- The credit reading trusts the configured `grant_usd` and `cycle_day`; a
  plan change (Max to Ultra, a renewal-date move) needs a config edit. A
  workspace spend limit in the Console is the recommended backstop
  (AB-3275).
- `leads list`/`leads check` show each subscription's weekly standing and
  notices; a credit pool's standing surfaces on the dispatch (refusal or
  override warning), not in the leads listing.

## Verification

- `cargo test --locked -p autobahn-client`: passes. New tests:
  `pools.rs` `the_soonest_reset_wins_and_a_spent_pool_falls_through`,
  `an_open_burn_window_beats_a_sooner_reset`,
  `a_credit_pool_expiring_soonest_is_preferred_in_its_burn_window`,
  `no_usable_pool_is_an_error_naming_each`, `a_tie_keeps_the_owners_order`;
  `credit.rs` `the_cycle_brackets_now_and_clamps_short_months`,
  `under_at_the_reserve_and_exhausted`,
  `the_burn_window_opens_before_the_cycles_end`,
  `a_failed_read_fails_closed_after_the_stale_bound`,
  `readings_are_cached_for_poll_minutes`,
  `parse_cost_sums_cents_and_refuses_pagination`,
  `the_spend_is_read_with_the_admin_key_and_the_filter` (loopback);
  `leads/tests.rs` `the_launch_runs_under_the_sooner_resetting_subscription`,
  `an_open_burn_window_wins_the_launch_over_a_sooner_reset`,
  `a_spent_subscription_falls_through_and_all_spent_launches_nothing`,
  `vendors_route_independently`; `config.rs`
  `api_credit_tables_parse_and_are_checked` and the `[leads]
  subscriptions` parsing tests; `tests/dispatch.rs`
  `an_api_worker_on_a_spent_credit_is_refused_without_the_override`.
- `.autobahn/pre-handoff`: clean.

## Left to do

- Surfacing a credit pool's standing in `leads list` beside the weekly
  pools, if the owner wants it at a glance rather than at dispatch.
- The guard covers dispatch; a long-running job that crosses the
  exhaustion line mid-flight is not stopped (the weekly budget has the
  same property by design).
