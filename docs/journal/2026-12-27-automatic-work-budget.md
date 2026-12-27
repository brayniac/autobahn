---
status: shipped
opened: 2026-12-27
updated: 2026-12-27
task: AB-2514
branch: task/ab-2514
prs: []
---
# Automatic work pauses at a share of the subscription's weekly quota

## Goal

Automatic work — headless subscription-billed workers, unattended leads
and the reviewer subagents they record — pauses at a share (default 50%)
of the Anthropic account's weekly quota, reserving the rest for the
owner's interactive use (owner decision 2026-12-27 on AB-2514, which
supersedes the per-project `max_tokens_per_day` plan and AB-2479's Q4
token default; `design/lead-sessions-in-tmux` version 9 records it). The
task said to investigate first whether the client can read the account's
weekly usage percentage the way Claude Code's `/usage` does, and that the
answer decides the mechanism.

## Investigation: the provider percentage is readable

On this machine (claude 2.1.358, 2026-12-27):

- `claude usage --help` prints the general help: no `usage` subcommand, as
  AB-2514 had recorded.
- `~/.claude/.credentials.json` holds `claudeAiOauth.accessToken` (scopes
  include `user:profile`), `expiresAt` and a refresh token. Claude Code
  refreshes the file; the client only reads it.
- `curl -H "Authorization: Bearer <accessToken>" -H "anthropic-beta:
  oauth-2025-04-20" https://api.anthropic.com/api/oauth/usage` returned
  HTTP 200 with `seven_day.utilization` 58.0, `utilization_precise` 57.3,
  `resets_at` 2027-01-02T23:00:00+00:00, and a `limits` array whose
  `kind: "weekly_all"` entry repeats the same numbers. It also carries
  per-model scoped limits (`weekly_scoped`) and a `seven_day_breakdown`
  by surface, plus many experimental null fields.
- Stability: the endpoint backs Claude Code's own `/usage` display, so it
  moves with Claude Code, not with us. `budget::parse_usage` reads
  `seven_day` and falls back to the `weekly_all` limit; a fixture test
  holds the observed shape.

So basis (a) of AB-2514 applies: pause automatic work when the account's
weekly percentage is at or past `automatic_share`. No token arithmetic, no
attribution, multi-machine consistent for free.

## What shipped

`crates/autobahn-client`:

- `budget.rs`: `Budget` (cached readings, five minutes per subscription,
  shared by `dispatch` and the leads loop), `Standing`
  (Unlimited/Under/Spent/Unknown), the OAuth fetch and `parse_usage`.
- `config.rs`: `[subscriptions.<name>]` (`automatic_share` default 0.5,
  `credentials`, `usage_url`), `subscription = "<name>"` on workers and on
  `[leads]`, with parse-time checks (missing entry, share outside 0..1, a
  subscription key on a non-subscription-billed worker).
- `leads/`: the loop evaluates the budget each round; spent means no
  launch (`decide::Input::over_budget`) and the notice
  `budget-<name>-spent` (one kind per state since the review fixes);
  a running lead is never wound down for it. `leads list` and `leads
  check` print the usage against the share.
- `dispatch.rs`: a dispatch of a worker naming the subscription, past the
  share, pushes a warning onto the job and raises the same notice, and
  proceeds (owner decision: warn, not refuse).

Docs: docs/design.md "The automatic-work budget (AB-2514)"; the tracker
doc `design/lead-sessions-in-tmux` sections 8 and 11 updated to version 9,
then version 10 with the review's wording fixes
(the 2026-12-27 owner decision; Q4's token default marked superseded).

## Decisions

- **Provider percentage over tracker attribution.** Readable (above), and
  the owner's rationale wants one shared pool that interactive use also
  drains. The fallback basis (b) (`weekly_quota_tokens`, tracker sums) is
  not implemented and its config key not added; reopen if the endpoint
  goes away.
- **No weekly reset anchor in config.** The endpoint serves `resets_at`,
  so the anchor the task wanted "configurable rather than guessed" is not
  needed. A reading whose `resets_at` passed counts as a fresh, unspent
  window until the provider serves a new one, so the rollover frees the
  budget without a successful fetch (`budget.rs`,
  `the_window_rolls_over_at_the_providers_reset`).
- **Unreadable budget fails open, with a notice.** A transient outage
  must not stop all automatic work; `max_sessions_per_day` and
  `max_concurrent` still bound spend, and the last reading of the current
  window serves while one exists. Reopen if an outage ever lets automatic
  work eat the reserve.
- **Share bounds are literal.** `automatic_share = 0` pauses with no
  usage read at all (so it works with no credentials), and `1` never
  pauses, even at 100% used — both from AB-2514's acceptance criteria.
- **Explicit `subscription` keys, no implicit default.** A worker without
  the key has no budget even when `[subscriptions]` has one entry: workers
  of other vendors (codex, agy) are also `billing = "subscription"`, and
  guessing which entry applies would bind them to the wrong account.
  AB-3041 (several subscriptions, routing by reset time) extends the same
  shape.
- **One `[leads]`-level subscription, not per project.** A state
  directory has one profile and so one login; every lead on the client
  bills the same account.
- **Scoped model limits ignored.** The endpoint also reports per-model
  weekly limits (`weekly_scoped`); the budget reads only `weekly_all`,
  since the owner decision is about the account's weekly quota. Reopen if
  a model cap keeps pausing interactive work while the overall budget
  stays under the share.

## Ruled out

- Reading Claude Code's local state for the percentage: `~/.claude.json`
  and `stats-cache.json` carry token counts per day and cache flags, not
  the account's weekly utilization; only the OAuth endpoint has it.
- Refusing dispatches at the cap: owner decision on AB-2514 says warn and
  proceed, so a person can still spend the reserve deliberately.

## Verification

- `cargo test -p autobahn-client`: passes (budget unit tests, the leads
  loop against a fake usage source — refusal at/over the share with a
  notice, launch under it, no wind-down of a running lead, share 0 and 1,
  the weekly rollover — and `tests/dispatch.rs`
  `a_subscription_dispatch_over_the_automatic_share_warns_and_proceeds`).
- `.autobahn/pre-handoff`: clean.

## Review fixes (2026-12-27)

The T2 review reproduced two defects and probed the token paths; the lead
applied the fixes on the branch:

- A `credentials` value of `~/.claude/.credentials.json` (the documented
  example) was read literally, found no file, and the budget failed open.
  A leading `~/` now expands against HOME, and the unset default honors
  `CLAUDE_CONFIG_DIR` (`resolve_credentials_path`, with tests).
- The Spent notice's message carries the live percentage, and `set_notice`
  stamped every message change with a fresh `since_ms` — the key sessions'
  seen-markers use — so each new reading re-notified every session. Only
  `set_budget_notice` now keeps `since_ms`, and it keeps it per state: the
  spent and unreadable states are different kinds (`budget-<name>-spent`,
  `budget-<name>-unknown`), so a state change is a new notice and a moving
  percentage is not, while every other notice keeps the old behaviour
  (`a_budget_notices_since_holds_while_the_usage_moves`).
- `usage_url` accepted any scheme and host silently; the request carries
  the account's OAuth token as a bearer header, and the reviewer's probe
  received it over plain http. The URL is now parsed (the `url` crate):
  https required, plain http only to a parsed loopback host (for tests),
  userinfo refused in every scheme (the re-review's probe passed
  `http://localhost:x@evil.example/` through the first, prefix-matching
  check). Subscription names are restricted to characters safe in a notice
  file name, and a non-default endpoint is logged at fetch.
- `token_of` and the share-0 short-circuit had no direct tests (the
  reviewer's expiry and read-anyway mutations survived); both have them
  now, and `leads check`/`leads list` name subscription-billed workers
  that carry no `subscription` key, which no budget covers.

The review's remaining notes (budget notices can outlive a removed
`[leads]` subscription, failed reads are retried every round, no test
pins the service sharing the dispatcher's budget cache) are follow-up
work, filed as AB-3080.

## Left to do

- AB-3041: several subscriptions, routing automatic work by reset time
  and tapering the reserve before each reset; the per-subscription state
  here is shaped for it.
- The share may be adjusted up once everything is fully automated (owner
  note on AB-2514).
- AB-3080, the follow-up task from the review (stale budget notices,
  failed-read retry pacing, the shared-cache test).
