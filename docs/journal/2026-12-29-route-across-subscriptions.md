---
status: shipped
opened: 2026-12-29
updated: 2027-01-01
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
  `[subscriptions.<name>]`: `vendor`, `profile` (the login's config
  directory, expanded against the lead environment's home) and
  `profile_env` (for vendor `"claude"` only `CLAUDE_CONFIG_DIR`, the
  default: another variable would launch one login and meter another, so
  the parse refuses it). An
  unset `vendor` reads as `"claude"` for the profile variable and the
  usage reading. A subscription of another vendor has no usage reader, so
  the parse requires its `automatic_share` to be 1 (never gated) or 0
  (paused) and refuses `credentials`, `keychain_service` and `usage_url`
  on it; `credentials_file()` is `None` for it.
  The `[subscriptions.<name>.api_credit]` table: `grant_usd` and
  `cycle_day` (required; no API reports either, AB-3275), `admin_key_env`
  with `api_key_id` or `workspace_id` (the cost query's filter),
  `reserve_usd` (required, 0 allowed), `burn_window_hours` (default 24),
  `poll_minutes` (30),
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
  on a failed read, and then fails closed (`CreditStanding::Unknown`). The
  reading carries the response's `data_refreshed_at`; null or absent is
  no reading (Unknown). The spend is the endpoint's total plus the
  client's recorded cost of the credit-backed jobs since
  `data_refreshed_at`, or the recorded cost of the whole cycle when that
  is more. A job of the cycle whose agent ended on the API's "credit
  balance is too low" error (or `claude -p`'s "Credit balance too low")
  makes the credit exhausted until the cycle ends: `is_terminal_too_low`
  matches a stream-json `result` with `is_error`, or an assistant message
  Claude Code wrote itself for an API error (model `<synthetic>`,
  `isApiErrorMessage`, or an `error` field), and the error of a failed
  job; never a user message, a tool_result or the model's own text, and
  not the worker log. The per-credit ledger (`record_ledger`,
  `read_ledger`): `<state>/credit/<hex name>.json`, one entry per job (id,
  end time, cost, the error flag), written under an `flock` on its
  `.lock` file and replaced by rename, so a repeated write leaves one
  entry and several supervisors can write at once; entries older than 62
  days are dropped. The cost request follows no redirect, since it
  carries the Admin API key.
- `leads/mod.rs`: the round evaluates every `[leads]` subscription's
  standing (`lead_pools`), and `route_for` picks with `pools::choose`
  among those that apply to the lead command: the singular `[leads]
  subscription`, and a list entry with no explicit `vendor`, apply to
  every command, as before routing; an entry with an explicit `vendor`
  applies only to commands of that vendor. With `[leads]` subscriptions
  configured and none that applies, the route is `Route::Unserved`: no
  launch, and a `lead-route` notice naming the vendor; `Route::None`
  (launched under none) is left only for a config with neither key. The
  launch env carries
  `AUTOBAHN_LEAD_SUBSCRIPTION` and the profile variable, and the launch
  record (`state::Current.subscription_reason`, and `profile`, the
  `CLAUDE_CONFIG_DIR` the launch set) and the log line name the pool and
  the reason. With every pool spent, nothing launches and each
  subscription keeps its own AB-3628 notice. `lead_logins` checks every
  listed claude login in its own profile with its own credentials file;
  the launch preflight uses the chosen subscription's login (even when its
  profile is the service's own), and the credentials notices and owner
  task cover every login and name it. A dead routed lead's usage is read
  from its recorded profile, and the at-prompt owner question names that
  login.
- `budget.rs`: the usage reading's OAuth token comes from the routed
  subscription's profile (its `credentials_file`), so two logins read two
  different quotas; a subscription of another vendor is never read with a
  Claude login (`standing` and `fetch` both refuse it).
- `dispatch.rs`: the API-credit guard. A `billing = "api"` worker with
  `api_credit = "<name>"` is refused — before the claim, so the task is
  left as it was — while the pool's credit is exhausted (at or under
  `reserve_usd`) or unreadable. `allow_over_credit = true` proceeds; the
  override is logged (`tracing::warn!`) and is a warning on the job. This
  guard fails closed, unlike the weekly budget's warn-and-proceed
  (AB-2514/AB-3693): API billing past the credit charges real money.
  `credit_jobs` reads the client's records for it: the credit's ledger,
  and the ended job directories on this machine that the ledger lacks, of
  every worker backed by the same credit (whatever credit the job's spec
  names, or, for an API-billed job, none: AB-3983) or whose spec names this
  credit, even when its worker has moved to another credit or is gone;
  each is counted whole at its end with the cost its agent reported. A
  running job is not counted.
  An unreadable ledger, or the unreadable spec of an ended job of a backed
  worker, refuses the dispatch. `credit_entry_of` and
  `record_credit_job` build and write a job's entry; the job's spec
  records its credit (`Spec.api_credit`, since the worker config in the
  spec never carries `api_credit`). The supervisor writes the entry when
  the job ends (after `supervise_main` or `recover_main` returns; a
  failure is logged), and `gc.rs` writes it before it removes anything of
  an ended job, keeping the job when the write fails.
- `dispatch/scope.rs`: an attended caller is warned when the worker is on
  none of the `[leads]` subscriptions (`subscriptions`, else
  `subscription`), since a lead may be launched under any of them.
- `leads/cli.rs`: the listing's session block names the pool and the
  reason (`under subscription <name> (<reason>)`), beside AB-3628's
  per-subscription budget lines. `leads check` prints, per project, the
  subscription the next launch would run under and why (`route: ...`),
  and runs the preflight in that subscription's login; for
  `Route::None` it says the launch is under no subscription, and an
  unserved command makes the check fail. `check_with` takes the budget
  and the preflight environment, so a test runs the whole check.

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
- **Vendors are independent, but only when the owner says so**:
  `route_for` matches an explicit `vendor` against the lead command's
  vendor, so a spent claude account never pauses an agy lead
  (`vendors_route_independently`). A subscription with no explicit
  `vendor`, and the singular key, apply to every lead command: the
  command's vendor is its program's file name, so a wrapper script
  (`/opt/claude-lead`) would otherwise match no pool and launch ungated
  (`a_subscription_without_a_vendor_gates_every_lead_command`). Rotation
  stays across the owner's own logins; nothing pools a subscription
  across users (the Antigravity terms note in the task).
- **No usage reader, no fractional share**: only claude's usage endpoint
  is read. A subscription of another vendor states its standing outright
  (`automatic_share` 1 or 0), and no Claude login is read for it
  (`another_vendor_is_never_metered_with_a_claude_login`). Reopen when
  another vendor's quota can be read.
- **Each login is checked in its own profile**: the round's credentials
  check used the primary's file, so a launch routed to the service's own
  profile reused the primary's (missing) login and was blocked. Every
  listed claude login is checked with its own file
  (`the_routed_preflight_checks_the_chosen_login_in_the_services_own_profile`,
  `the_routed_preflight_checks_and_seeds_the_chosen_profile`). An expired
  login blocks only the launches routed to it, and does not fall through
  to another pool, while a cached usage reading still routes there. Once
  its reading fails it is unknown and falls through (Known limits).
  Reopen if the owner wants a fall-through for the expired login itself.
- **The credit guard fails closed and the override is per pool**:
  exhausted and unreadable are both refused, because the fallback reading
  (grant minus measured spend, AB-3275) lags 4-24 h and an unguarded miss
  bills real money; `reserve_usd` covers the lag. `allow_over_credit`
  lives on the `api_credit` table, not globally, so overriding one
  account's guard does not loosen another's.
- **`reserve_usd` is required** (a departure from AB-3275's sketch,
  which gives it no default and treats it as optional): the guard relies
  on the reserve for the 4-24 h data lag and for jobs that have not
  reported a cost, so the owner must choose it; `reserve_usd = 0` is
  allowed when written out (`api_credit_tables_parse_and_are_checked`).
- **The guard's job records live in a per-credit ledger, not only in job
  directories**: gc removes an uploaded job's directory after a day by
  default, and with it the trajectory the cost and the credit error were
  read from, so a spent credit or a too-low error was forgotten a day
  later (`a_jobs_cost_spends_the_credit_for_every_worker_after_gc`,
  `a_credit_too_low_error_refuses_the_next_dispatch_after_gc`). The
  ledger is keyed by the credit, so every worker on the credit sees every
  entry.
- **Only the agent's terminal error exhausts the credit**: matching the
  text on every trajectory and log line let a successful job that read
  this repository's CHANGELOG block the credit for the whole cycle
  (`a_job_that_only_quotes_the_credit_error_leaves_the_credit`,
  `only_the_agents_terminal_error_is_the_credit_error`).
- **A configured `[leads]` subscription list never leaves a lead
  ungated**: a command none of the entries applies to (a vendor-`claude`
  entry and the wrapper `/opt/claude-lead`, or `automatic_share = 0` with
  another vendor) launched with no budget and no message; it now waits
  with a notice
  (`a_command_no_configured_subscription_serves_is_not_launched`,
  `leads_check_prints_the_route`).
- **A lead is never launched on API billing**: credit pools do not enter
  `route_for`; they gate `billing = "api"` dispatches instead. A lead is
  an interactive-shaped session under a login; the credit is spent only
  through API keys (AB-3275), which is what workers use.
- **The credit-preference criterion is declined for now**: "a pool whose
  credit expiry is sooner than every weekly reset is preferred in the
  burn window" needs an unattended lead to dispatch API-billed workers,
  which AB-3126 refuses (`dispatch/scope.rs`). The owner kept that rule on
  2026-12-29 (AB-3908): the guard stays, and an unattended lead never
  spends API credit. The owner or an attended lead can still dispatch an
  API worker, and the guard applies. Reopen if the owner wants the credit
  used up automatically before it expires. Here `Pool::of_credit`
  and the pure choice exist
  (`a_credit_pool_expiring_soonest_is_preferred_in_its_burn_window`), but
  no launch or dispatch uses them.

## Amendments to AB-3275's recommendation

`docs/journal/2026-12-28-api-credit-reading.md` ("Decisions") is adopted,
with these changes:

- **A null `data_refreshed_at` is Unknown, not records-only**: AB-3275
  says to fall back to the client's own records. The client's records see
  only the jobs this machine ran, not other use of the key, and a job's
  cost only once it has ended, so a records-only reading could let spend
  past the grant; the guard refuses instead. The cost: at the start of a
  cycle, before any data covers it, credit-backed dispatches are refused
  unless `allow_over_credit`. Reopen if the owner wants records-only at
  cycle start.
- **No admin key is Unknown, not records-only**: the same reason.
- **A job is counted whole at its end time**: AB-3275 adds the cost of
  jobs "after" `data_refreshed_at`; a job that ran across it is counted
  in full, after it, which double-counts toward stopping early (the safe
  side AB-3275 accepts for `ending_at`).
- **How a job is priced**: AB-3275 leaves it to this task. It is the cost
  the agent reports in its trajectory (`total_cost_usd` for claude, via
  `autobahn_types::usage`), kept in the credit's ledger once the job
  ends. A running job is not counted, and one killed before its result
  line adds nothing; `reserve_usd` must cover both. Reopen if a running
  job's spend must count.
- **The "credit balance is too low" error** is matched only in the
  agent's own terminal error (a `result` with `is_error`, or a message
  Claude Code wrote for an API error) and the error of a failed job, in
  both texts AB-3275 names, and holds until the cycle ends (AB-3275 says
  "until the next cycle day"). The status code is still uncaptured
  (AB-3275's left-to-do); the match is on the text. The cycle starts at
  00:00 UTC on `cycle_day`, before the renewal's unpublished time of day,
  so an error between midnight UTC and the new grant's arrival is
  recorded in the new cycle and exhausts the credit for the whole new
  cycle. To clear it once the grant has arrived, the owner removes that
  job's entry from `<state>/credit/<hex name>.json` (its job directory
  too, while gc has not removed it), or sets `allow_over_credit`. Reopen
  if the renewal time can be read.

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
- **Treating the credit arm as following AB-3275 while skipping its
  refresh time and recorded-cost parts** (the first review): the guard
  then trusted a lagging total alone. Both parts are built, with the
  amendments above.
- **Raising gc's retention to keep the credit's job records**: it keeps
  whole job directories (worktrees, trajectories) for a month to save
  three numbers per job; the ledger keeps just those.
- **Fixing the lost records without narrowing the error match**: a false
  match would then block the credit for the whole cycle, with no gc to
  end it.
- **Scanning the worker log for the error**: the log holds whatever the
  agent's tools printed, the same false matches as the tool_results.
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
- The client's job records are this machine's: credit-backed jobs run by
  another client, or other use of the key, count only once the cost
  endpoint has them.
- What can still go out past the reserve: the spend of jobs still
  running (counted only when they end), of jobs killed before their
  result line (never counted by the client), of queued jobs and of
  concurrent dispatches (each checked against the same standing at its
  dispatch), whenever their total is more than `reserve_usd`. A job
  queued behind a worker's `max_jobs` is checked at its dispatch only,
  not again when it starts, so a credit spent meanwhile does not stop it.
- A job directory whose state cannot be read is left out of the guard's
  records (its worker is not known), and so is its cost; the ledger entry
  written when it ended still counts. Unreadable specs of a backed
  worker's ended jobs, and an unreadable ledger, refuse the dispatch.
- The ledger's file is named after the subscription. Renaming the
  subscription starts an empty ledger: the costs the old one held count
  only once the cost endpoint has them, and a recorded too-low error is
  lost for good, since the cost endpoint never reports one. Jobs whose
  directory gc has not removed still count for a worker that is still
  backed. Rename the file with the subscription.
- Once gc has removed the directory of a job whose spec names no credit,
  its cost counts only through the cost endpoint, and its too-low error is
  lost: neither the supervisor nor gc writes a ledger entry for a job whose
  spec names no credit, since they do not read the config.
- A project's launch notices (`lead-route`, `unsandboxed`, `lead-tools`,
  `preflight`, `launch`) are set and cleared only by a round's launch pass.
  It skips a project with a session on record, one whose `lead_demand`
  call failed, and one the owner's "disable" answer turned off; such a
  project's notice can describe the last pass that evaluated it. A
  project turned off by the owner's answer stays in `enabled_projects()`,
  so its notices are not cleared while it stays listed and disabled. Once
  the project is unlisted, or `[leads]` is off, they are cleared
  (AB-3983).
- An idle second login whose access token expired reads as unknown, so
  routing skips it, and since no lead then runs under it, nothing
  refreshes the token: the pool stays skipped until the owner runs
  `claude` in that profile. No token refresh is built here.

## Verification

- `cargo test --locked -p autobahn-client`: passes. Tests:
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
  `the_spend_is_read_with_the_admin_key_and_the_filter` (loopback),
  `the_clients_own_records_cover_the_lag_and_floor_the_spend`,
  `a_jobs_credit_too_low_error_is_exhaustion`,
  `no_data_refreshed_at_is_no_reading`,
  `a_redirect_from_the_cost_endpoint_is_not_followed`;
  `budget.rs` `another_vendor_is_never_metered_with_a_claude_login`;
  `dispatch/scope.rs`
  `another_caller_is_warned_against_every_listed_subscription`;
  `leads/tests.rs` `the_launch_runs_under_the_sooner_resetting_subscription`,
  `an_open_burn_window_wins_the_launch_over_a_sooner_reset`,
  `a_spent_subscription_falls_through_and_all_spent_launches_nothing`,
  `vendors_route_independently`,
  `a_subscription_without_a_vendor_gates_every_lead_command`,
  `the_routed_preflight_checks_the_chosen_login_in_the_services_own_profile`,
  `the_routed_preflight_checks_and_seeds_the_chosen_profile`,
  `a_dead_routed_lead_is_read_and_asked_about_in_its_own_profile`,
  `leads_check_names_the_route_and_checks_its_login`; `config.rs`
  `api_credit_tables_parse_and_are_checked` and
  `lead_subscriptions_route_by_profile_and_are_checked`;
  `config.rs` also refuses a claude `profile_env` other than
  `CLAUDE_CONFIG_DIR` and a missing `reserve_usd`; `credit.rs`
  `a_ledger_write_is_safe_to_repeat_and_drops_old_entries`,
  `concurrent_ledger_writes_keep_every_entry`,
  `an_unparseable_ledger_is_an_error_and_is_not_overwritten`,
  `only_the_agents_terminal_error_is_the_credit_error`; `leads/tests.rs`
  `a_command_no_configured_subscription_serves_is_not_launched`,
  `leads_check_prints_the_route`; `tests/dispatch.rs`
  `an_api_worker_on_a_spent_credit_is_refused_without_the_override`
  (asserts the override's log line),
  `a_credit_too_low_error_refuses_the_next_dispatch_after_gc`,
  `a_jobs_cost_spends_the_credit_for_every_worker_after_gc`,
  `a_job_that_only_quotes_the_credit_error_leaves_the_credit` and
  `an_unreadable_credit_ledger_refuses_the_dispatch`. Each new test was
  checked to fail with the change it covers reverted: the gc tests with
  the ledger read dropped, the cost test with the cost dropped, the
  quoting test with the old every-line match, the route tests with
  `Route::None` for an unserved command, and `leads_check_prints_the_route`
  with `check` dropping `launch_lines`' output. Counting only the
  dispatched worker cannot be reverted alone: the ledger is keyed by the
  credit, not the worker, and the cost test dispatches on the other
  worker first.
- `.autobahn/pre-handoff`: clean.

## Follow-up (AB-3983)

Leftovers from the last review of AB-3041:

- **A backed worker's API-billed job whose spec names no credit counts**:
  `credit_jobs` (`crates/autobahn-client/src/dispatch.rs`) reads the entry
  of an ended job of a worker in `workers` from its directory through
  `job_entry`, whatever its spec's `api_credit` says, as long as a spec
  that names none belongs to a job whose state records `billing = "api"`;
  before, a job whose spec named none (dispatched before AB-3041, or before
  its worker got `api_credit`) was left out until the cost endpoint had its
  spend (`a_backed_workers_job_whose_spec_names_no_credit_spends_the_credit`).
  A job the worker ran while its billing was `subscription` names no
  credit either, and spent none: counting its notional cost could refuse
  every dispatch on the credit as exhausted once the owner moves the
  worker to `api` (`a_backed_workers_subscription_job_leaves_the_credit`).
  The state has held the job's billing since dispatch was added (91bd518),
  without a serde default, so there is no state without it to read. A job
  naming no credit, of a worker the credit does not back, does not count
  (`an_unbacked_workers_job_whose_spec_names_no_credit_leaves_the_credit`).
  `credit_entry_of` still needs the spec's credit: the supervisor and gc
  write an entry only to the ledger the job names, since they do not read
  the config.
- **Fail-closed paths under test**: an unreadable spec of a backed
  worker's ended job refuses the dispatch
  (`an_unreadable_spec_of_a_backed_workers_job_refuses_the_dispatch`), a
  failed job's "credit balance is too low" error exhausts the credit
  (`a_failed_jobs_credit_too_low_error_exhausts_the_credit`), and gc keeps
  a job whose ledger entry it cannot write
  (`gc_keeps_a_job_whose_ledger_entry_cannot_be_written`, unix, skipped
  as root). Each fails with its path reverted.
- **Launch notices of an unlisted project are cleared**: `round`
  (`crates/autobahn-client/src/leads/mod.rs`) calls
  `clear_unlisted_launch_notices`, which removes the `lead-route`,
  `unsandboxed`, `lead-tools`, `preflight` and `launch` notices of every
  project not in `enabled_projects()`: removed from the config,
  `enabled = false`, or `[leads]` off
  (`launch_notices_are_cleared_when_their_project_is_unlisted`). With
  `[leads]` off, no registration and no session on record, `run_every`
  runs no round at all, so after a restart in that state these notices
  would stay for good; each pass that runs no round calls
  `clear_idle_notices`, which clears them for every project, with the
  client-wide `host-<gate>` notices (AB-4231) and the `tmux`, `socket`,
  `credentials` and `credentials-expiring` notices, all set only in a
  round (`run_every_with_leads_off_clears_the_round_notices`). The budget
  notices are left: dispatch writes them too, and each expires at its
  window's reset. `keeps-dying` is left out here; it is AB-4263's subject.
- AB-4676: a service that has registered keeps running rounds after
  `[leads]` goes off, so `clear_idle_notices` does not run, and
  `credentials_preflight` returned before it touched its notices when no
  enabled project is led with claude: the `credentials` notice stayed
  until the next restart. It now clears `credentials` and
  `credentials-expiring` before that return, and leaves the credentials
  task and its question as they are (AB-4449's rules own them)
  (`a_credentials_notice_is_cleared_by_the_round_after_leads_go_off` in
  `crates/autobahn-client/src/leads/tests.rs`).

## Left to do

- Surfacing a credit pool's standing in `leads list` beside the weekly
  pools, if the owner wants it at a glance rather than at dispatch.
- The guard covers dispatch; a long-running job that crosses the
  exhaustion line mid-flight is not stopped (the weekly budget has the
  same property by design).
- Follow-ups recorded, not built:
  - Per-model weekly limits do not steer the routing: `parse_usage` in
    `budget.rs` ignores `weekly_scoped`, so a pool whose model-scoped
    weekly limit is spent still looks usable.
  - A worker that names a subscription but sets no profile runs under the
    default login, whatever its `subscription` says; only lead launches
    select a login by profile.
  - Job notices are scoped by profile, so a lead on one login does not
    see the notices of jobs dispatched under another.
