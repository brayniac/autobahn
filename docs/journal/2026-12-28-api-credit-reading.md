---
status: shipped
opened: 2026-12-28
updated: 2026-12-28
task: AB-3275
branch: task/ab-3275
prs: []
---
# How to read an Anthropic account's remaining monthly API credit

## Goal

AB-3041's API-credit arm (owner decision 2026-12-28) spends the monthly API
credit that comes with a Max or Ultra plan, and it needs a mandatory spend
guard. The guard needs a reading of the credit left. The OAuth usage endpoint
that `crates/autobahn-client/src/budget.rs` reads reports only the
subscription's weekly utilization
(`docs/journal/2026-12-27-automatic-work-budget.md`). This investigation asks
what official surfaces report the credit, and recommends the shape of the
guard.

Method: official documentation only, read on 2026-12-28 as the Markdown the
docs site serves (the page URL with `.md` appended) and the support article's
HTML. No credential was read, no authenticated or billable API call was made,
and the `ant` CLI was neither installed nor run.

Sources, cited below by their short name:

- [credits]: https://platform.claude.com/docs/en/about-claude/api-credits-for-subscribers
- [support]: https://support.claude.com/en/articles/17154008
- [analytics]: https://platform.claude.com/docs/en/manage-claude/usage-cost-analytics-api
- [legacy]: https://platform.claude.com/docs/en/manage-claude/usage-cost-api
- [admin]: https://platform.claude.com/docs/en/manage-claude/admin-api
- [admin-keys]: https://platform.claude.com/docs/en/manage-claude/admin-api-keys
- [admin-ref]: https://platform.claude.com/docs/en/api/admin
- [spend-api]: https://platform.claude.com/docs/en/manage-claude/spend-limits-api
- [rate-limits]: https://platform.claude.com/docs/en/api/rate-limits
- [workspaces]: https://platform.claude.com/docs/en/manage-claude/workspaces
- [webhooks]: https://platform.claude.com/docs/en/manage-claude/organization-webhooks
- [errors]: https://platform.claude.com/docs/en/api/errors
- [cli-auth]: https://platform.claude.com/docs/en/cli-sdks-libraries/cli/authentication
- [cli-using]: https://platform.claude.com/docs/en/cli-sdks-libraries/cli/using
- [activities]: https://platform.claude.com/docs/en/api/compliance/activities
- [compliance]: https://platform.claude.com/docs/en/manage-claude/compliance-api-access
- [cc-errors]: https://code.claude.com/docs/en/errors
- [llms]: https://platform.claude.com/llms.txt (the docs index)

## Result

No official surface reports the credit balance or the credit grants to a
program. The balance and its expiry date are shown only on the Console's
Billing page. The Usage and Cost Analytics API reports spend, and its cost
amounts are "before any credits are applied", so the remaining credit can be
derived as the grant minus the spend measured since the cycle began. The
cycle date is not readable through any API and has to be configured.

## Background: how the credit works

- Max gets $100 USD a month and Ultra $200 USD; the credit goes to the one
  Console organization linked to the plan [credits, "API credit amounts";
  support].
- It covers the Claude API, Managed Agents, the Agent SDK and the playground,
  not Claude Code or cloud platforms [credits, "What the credits cover"].
  `claude -p` and the Agent SDK are covered when run with an API key from the
  linked organization; when signed in with the plan they draw on the plan's
  limits instead [support, FAQ "Does this cover claude -p?"].
- Credits "arrive each billing cycle, shortly after your plan payment is
  processed" (monthly on annual plans), "expire at the end of each billing
  cycle" and don't roll over [credits, "How credits are applied"].
- They are spent before purchased credits, and auto-reload reloads the
  purchased balance even while included credits remain [credits, "How credits
  are applied"].
- With no other credits, requests stop until the next grant and return "Your
  credit balance is too low to access the Anthropic API. ..." [credits, "When
  credits run out"]. The HTTP status of that response is not documented on
  that page; [errors] lists 402 `billing_error` for "an issue with your
  billing or payment information", which may or may not be it.
- Credit-paid usage counts toward the organization's monthly spend cap, which
  resets on the first of each calendar month, not on the billing cycle
  [credits, "Spend limits and rate limits"; rate-limits, "Spend limits"].

## Q1: does the Admin API or the analytics API expose the credit?

No. Only spend is exposed.

- The Admin API reference has no billing, credit or balance resource. Its
  groups include API keys, external keys, external storage, federation,
  invites, service accounts, users, workspaces, rate limits, compliance, IP
  allowlist, usage and cost reports, MCP tunnels, analytics, spend limits,
  RBAC, plugins, connectors, telemetry destinations, webhooks, project data
  controls, project tags, Academy enrollments, Claude Code settings and
  Claude Tag [admin-ref, section headings]. `GET /v1/organizations/me`
  returns only `type`, `id` and `name` [admin-ref, "Get Current
  Organization"].
- `GET /v1/organizations/analytics/cost` reports cost in USD. Each row's
  `cost` holds `amount` ("the cost after discounts and before any credits are
  applied"), `list_amount`, `currency` and `requests`, as decimal strings in
  cents [analytics, "Cost endpoint"].
  `GET /v1/organizations/analytics/usage` reports tokens and requests
  [analytics, introduction]. Both are beta and need the header
  `anthropic-beta: analytics-usage-cost-2026-08-24` [analytics].
- Credential for a Console organization: an Admin API key (`sk-ant-admin...`)
  or an OAuth token with the `org:admin` scope [analytics, introduction;
  admin, "Authentication"]. Only members with the admin role can create the
  key or get the token [admin, "Authentication"; admin-keys]. The Admin API
  also accepts a personal or service account key scoped to the organization,
  with its linked account's permissions [admin, "Authentication"]. The
  `read:analytics` scoped key is for Claude Enterprise organizations only
  [analytics, introduction]. No read-only cost credential is documented for
  a Console organization.
- Availability: "an individual Claude Console account can't create an Admin
  API key"; it must first set up an organization in the Console's
  Organization settings [admin, "Availability"]. The claim flow links a
  Console organization in which the claimer has the Admin or Billing role
  [credits, "Before you start"], so the reading needs an admin role in that
  organization.
- Spend limits: `GET /v1/organizations/spend_limits/effective` returns
  `period_to_date_spend` beside each limit, but the reference says it is
  "Supported for Claude Enterprise organizations only, not for Claude Console
  organizations" [admin-ref, "List Effective Spend Limits"], and the guide
  says the whole Spend Limits API is Enterprise-only [spend-api]. The
  reference puts both listing and setting Console organization and workspace
  limits "in an early access preview" [admin-ref]. The two pages disagree on
  Console access to the Spend Limits API; neither reports credit.
- The legacy `GET /v1/organizations/cost_report` also reports only cost
  [legacy].

## Q2: grant minus measured spend

This is the only programmatic derivation the documentation supports.

- Spend: sum `cost.amount` from `/analytics/cost` over the cycle. Amounts are
  before credits, so they are the spend the credit absorbs [analytics]. Rows
  can be filtered by `workspace_ids[]` and `api_key_ids[]`; `api_key_ids[]`
  "matches every request the key authenticated" [analytics, "Actors"]. Rows
  can be grouped by `product` [analytics, examples]. Filtering by the key
  that the credit arm uses keeps out organization usage the credit does not
  cover, such as Claude Code [credits, "What the credits cover"].
- Range rules: `starting_at` on or after 2026-01-01 and within the last 365
  days; at most 31 days a request; `ending_at` required with
  `time_bucket_width`; buckets are `1m` (24-hour span at most), `1h` or `1d`
  in UTC; ends round down to a bucket boundary [analytics, "Date ranges and
  time buckets"]. One billing cycle fits in one request's range, but not in
  one page: results are paginated, `limit` is "Number of rows per page
  (1-1000, default 20)", time buckets count as rows, and the default order
  is largest `amount` first [admin-ref, "Get Cost By Dimension"]. A month of
  hourly buckets is ~744 rows, so a reader that takes only the first page at
  the default limit sums the 20 costliest hours and undercounts. Follow
  `has_more`/`next_page`; a cursor can expire with HTTP 410, which means
  restarting from the first page. Omitting `time_bucket_width` returns the
  range as one total row, which avoids pagination entirely.
- Lag: "Data typically refreshes within 4 hours of the underlying usage and
  can take up to 24 hours". Each response carries `data_refreshed_at`, after
  which data is missing or partial — and earlier usage might be too; the
  field is `null` when no data covers the range; values can change later
  [analytics, "Data freshness"]. The legacy report's cost data is daily and
  appears only after each UTC day ends [legacy, "How fresh is the data?"],
  so it is worse for a guard.
- Polling: the analytics page gives no polling rate in the sections read
  here. The legacy page says the API "supports polling once per minute for
  sustained use" [legacy, "What's the recommended polling frequency?"].
- Cycle boundary: credits arrive "shortly after your plan payment is
  processed" and expire "at the end of each billing cycle" [credits]. The
  billing-cycle date, and the time of day of renewal, are not exposed by any
  documented API. The Console's Billing page shows each credit's amount and
  expiry date [credits, "How credits are applied"; support, "How the credits
  work"], so the owner can read the date there and configure it. Also not
  documented: whether a grant's expiry and the next grant are the same
  instant, and how long "shortly after" is.
- Error terms: the derivation can be wrong when the plan changes mid-cycle
  (a Max-to-Ultra upgrade grants prorated credit at once) [credits, "If your
  plan changes"], when other products spend from the same organization and
  the filter misses them, and for usage in the last 4 to 24 hours.

## Q3: the `ant` CLI

No balance or credit reading is documented. The CLI exposes API resources as
`resource action` subcommands and documents them in the API reference
[cli-using, "Available resources"], and the Admin API reference has no
credit or billing resource [admin-ref]. What it does have is the cost
endpoint, for example `ant beta:organization:analytics:usage list`
[workspaces, "Usage and cost tracking"], with `:analytics:cost` alongside it
by the same pattern. An `org:admin` sign-in is `ant auth login` with the
admin scope, which needs the admin role [cli-auth, "Admin access"]. The
docs index lists no CLI billing page [llms].

## Q4: other official surfaces

- Console Billing page (`platform.claude.com/spending/billing`): shows the
  credits with amount and expiry date [credits; support]. It is a web page,
  not an API, and no export of it is documented.
- Console Cost and Usage pages: the analytics API's data "is similar to what
  the Usage and Cost pages of the Claude Console show" [analytics].
- Organization webhooks: the event types are `external_key.*`,
  `external_storage.*` and `user_profile.*`; none is about billing or credit
  [webhooks, "Event types"; admin-ref, webhooks `enabled_events`].
- Response headers: the documented headers report rate limits
  (`anthropic-ratelimit-*`), not spend or credit [rate-limits, "Response
  headers"].
- Workspace spend limits (Console): cap a workspace's monthly spend; a
  directly billed organization can add email notifications at an amount
  [workspaces, "Setting workspace limits"]. Usage at a limit you set returns
  HTTP 400 `invalid_request_error` with a message starting "You have reached
  your specified workspace API usage limits" [rate-limits, "Setting your own
  spend limit"]. The credits page recommends a workspace spend limit to cap a
  project [credits, "How credits are applied"]. These limits reset on the
  calendar month [spend-api, "Period"; rate-limits], not on the billing
  cycle. A limit on the default workspace "might not count or stop some
  usage" [workspaces].
- Compliance API Activity Feed: carries billing-adjacent events —
  `platform_prepaid_credits_purchased` with `amount_minor_units`, `currency`
  and `purchase_path: "api_credits"`, `extra_usage_credit_granted` ("A
  promotional usage credit grant was claimed") with no amount, and
  auto-recharge events [activities]. A Console Admin API key created while
  the Compliance API is enabled can read it [compliance]. No event is documented for the
  monthly plan grant, and none reports a balance, so it cannot feed the
  guard.
- Billing exports and invoices for this credit: not documented.

## Decisions

The recommendation for AB-3041's credit arm. Not built here.

- Reading: remaining = configured grant − measured spend since the cycle
  start. There is no balance to read, so the grant is configuration.
- Measured spend, primary: `GET /v1/organizations/analytics/cost` with
  `starting_at` at 00:00 UTC on the configured cycle day, `ending_at` now,
  no `time_bucket_width` (the range then returns as one total row, so no
  pagination), filtered to the credit arm's key (`api_key_ids[]`, which
  takes the key's `apikey_...` id, not its secret) or its workspace
  (`workspace_ids[]`). A reader that does bucket must set `limit=1000` and
  follow `has_more`/`next_page`, restarting from the first page on HTTP 410:
  the default page is 20 rows ordered by largest `amount`, which silently
  undercounts a month of hourly buckets. Credential: an Admin API key from
  an env var, sent with the beta header. Poll every 30 minutes at most
  often; the data lags 4 to 24 hours, so polling faster gains nothing.
  Starting the window at midnight UTC of the cycle day may count some spend
  from the end of the previous cycle; the error makes the guard stop early,
  which is the safe side.
- Measured spend, covering the lag: the analytics spend up to the
  response's `data_refreshed_at`, plus the cost of the credit arm's own jobs
  after it from the client's own records, so that work of the last hours
  counts. If the client's records for the whole cycle add up to more, use
  that. A `null` `data_refreshed_at` (no data covers the range) is treated
  as no analytics reading: the client-records-only arithmetic below applies.
  The freshness note that earlier usage can also be partial is one more
  reason the whole-cycle client total is kept as the floor. With `ending_at`
  now, the analytics total can already include partial usage after
  `data_refreshed_at`, which the client records then count again; that
  double-count errs toward stopping early, and the reference suggests
  `ending_at` at or before `data_refreshed_at` for stable results. How the
  client prices a job is AB-3041's to settle.
- Fallback, no admin key or the endpoint fails: the same arithmetic with the
  client's own records only, reset at the configured cycle day. An
  unreadable state, or a last successful poll older than the configured
  bound (the poll's age, not `data_refreshed_at`'s, which lawfully lags 4 to
  24 hours), fails closed for the credit arm (no new credit-arm dispatch),
  unlike the weekly-quota guard, which fails open, because this guard is the
  mandatory one.
- Guard: stop dispatching credit-arm work when remaining falls below a
  configured reserve. Treat the "credit balance is too low" error as
  exhaustion until the next cycle day; a `claude -p` worker can surface it
  as "Credit balance too low · Add funds: ..." instead [cc-errors], so match
  both. These errors appear only when the organization holds no purchased
  credit: "If the organization has other credits, requests continue using
  purchased credits" [credits, "When credits run out"], silently and past
  the grant, so the reserve and the measured spend are the only
  cycle-aligned protection on an organization that holds purchased credit
  (the workspace spend limit still caps the calendar month).
- Backstops for the owner, documented here, not code: give the credit arm
  its own workspace and key; set that workspace's monthly spend limit at or
  below the grant; keep the organization's purchased credit balance at zero
  and auto-reload off — only then does exhaustion stop requests with the
  error above instead of drawing on purchased credit [credits, "When credits
  run out"]. The workspace limit resets on the calendar month, so it backs
  up the guard but cannot replace it.
- client.toml shape, under the subscription the credit belongs to:

  ```toml
  [subscriptions.anthropic.api_credit]
  grant_usd = 100            # Max 100, Ultra 200
  cycle_day = 14             # day of month the plan renews; 29-31 clamp to month end
  key_env = "AUTOBAHN_CREDIT_API_KEY"   # inference key of the linked org
  admin_key_env = "AUTOBAHN_CREDIT_ADMIN_KEY"  # optional; enables the cost reading
  api_key_id = "apikey_..."             # cost filter: the key's id, not its secret
  workspace_id = "wrkspc_..."           # cost filter; alternative to api_key_id
  reserve_usd = 10           # stop when remaining < reserve
  poll_minutes = 30
  stale_minutes = 120        # last successful poll older than this fails closed
                             # (poll age, not data_refreshed_at age: the data
                             # itself lawfully lags 4-24 hours)
  ```

  The key names are a proposal; `grant_usd` and `cycle_day` are required
  because no API reports them, and with `admin_key_env` set, one of
  `api_key_id` or `workspace_id` is required so the cost query is never
  unfiltered (an unfiltered reading counts the whole organization, spend the
  credit does not cover included). `api_key_ids[]` takes the key's id;
  the secret in `key_env` cannot serve as the filter.

## Ruled out

- Reading the balance from an API: none documented (Q1, Q3, Q4). Reopen
  when the Admin API reference gains a billing, credit or balance resource.
- `spend_limits/effective` `period_to_date_spend`: Enterprise-only
  [admin-ref; spend-api], and it is per member and per calendar month.
  Reopen if it becomes available to Console organizations, and note the
  calendar-month period still differs from the billing cycle.
- The legacy `cost_report`: daily data that appears only after each UTC day
  ends [legacy]; `/analytics/cost` gives hourly buckets. Reopen only if
  `/analytics/cost` is withdrawn.
- Scraping the Console Billing page: not an API, needs a browser session.
  Reopen if the Console ships a billing export or a documented API for that
  page.
- Relying on the workspace spend limit alone: it resets on the calendar
  month, not the billing cycle [spend-api; credits]. Keep it as a backstop;
  reopen if spend limits gain a billing-cycle period.
- The OAuth usage endpoint in `budget.rs`: it reports the subscription's
  weekly utilization, not credit
  (`docs/journal/2026-12-27-automatic-work-budget.md`). Reopen if it gains
  credit fields.
- The Compliance API Activity Feed: no documented event for the monthly
  grant and no balance (Q4). Reopen if a grant event with an amount is
  documented.

## Verification

`.autobahn/pre-handoff` on this branch passes; the change is docs only. The
citations were checked against the pages fetched on 2026-12-28; a page can
change after that date.

## Left to do

- AB-3041: implement the guard and the `api_credit` table above.
- Before relying on the error text, capture the actual response to a
  credit-exhausted request (status code included); the docs give only the
  message.
- Capture the owner's Billing page expiry date against the plan's renewal
  date to set `cycle_day`, and note the gap before the next grant arrives.
