---
status: shipped
opened: 2027-01-01
updated: 2027-01-01
task: AB-5349
branch: task/ab-5349
prs: []
---
# An Accounts page: each client's subscriptions and quota standing

## Goal

The owner asked on 2026-12-31 to see the configured accounts with their
thresholds and quota on a page (AB-5349). Until now budget state was only
in `autobahn-client leads` and `leads check` on each machine, and the
server learned nothing about subscriptions: `NewClientRegistration`
(`crates/autobahn-server/src/service/clients.rs`) carried display, version,
tags, facts and lead projects only. The owner toggles shares by hand during
burn windows and wants the current values at a glance.

## What shipped

- `crates/autobahn-types/src/budget.rs`: `BudgetReport` and
  `SubscriptionBudget`, the wire type both sides share, with enums for the
  state, phase, pacing and the unread reason, each reading an unknown value
  as `other`, and `validate`, the bounds the server enforces and the client
  checks before it sends.
- `crates/autobahn-client/src/budget.rs`: `Budget::standing_cached`,
  `cached` and `failure`. A failed fetch records a fixed `Unread` reason,
  carried by a `Tagged` error that prints as the error it wraps with its
  chain, so `{e:#}` notice text is unchanged (`{e}` of a `Tagged` error
  prints the chain where the plain error printed only its top).
- `crates/autobahn-client/src/leads/accounts.rs`: `report` builds the
  summary from the round's `[leads]` standings and the cache for every
  other subscription, with the routing from client.toml and the lead
  projects the client registers (not those turned off on the machine).
  The round (`leads/mod.rs`) now registers after the budget read and
  registers again when the summary changes.
- Server: migration `0040_client_budget.sql` adds `clients.budget`;
  `register_client` validates and stores it; `ClientInfo.budget` is set
  only for the client's owner and an admin, not for a job's worker token
  or a held actor; a stored summary it cannot read is logged and flagged
  `budget_unreadable`.
- Web: `/accounts` and `/accounts.json` (`web/mod.rs`, `app.rs`,
  `web/src/pages/Accounts.svelte`), linked from `/leads`.

## Decisions

- **The wire type lives in `autobahn-types`.** One definition and one
  `validate` for client and server, so the client never sends what the
  server refuses. Reopen if the server needs a shape the client cannot
  build.
- **Enums read unknown values as `other`; no `deny_unknown_fields`.** A
  server older than a new state or field still accepts the registration;
  `register_client` on both routes already ignored unknown fields, which
  the new test in `crates/autobahn-server/tests/mcp.rs` pins.
- **A fixed reason, never the error.** `Standing::Unknown { message }` can
  hold a path, a command or a vendor's answer; the summary sends `Unread`
  (not signed in, expired, unreadable, no answer, no usage reader, not read
  yet). A fake's error in tests reads as `no_answer`.
- **Nothing is read for the summary.** A subscription the round did not
  read is taken from the service's cache with `standing_cached`, or
  reported `not_read`. Only the service's own dispatcher shares that
  cache (see Known limits). Reopen if the owner wants worker-only
  subscriptions read on a schedule.
- **The unread reason is the last fetch's failure, else `not_read`.** A
  cached reading of a window that has reset used to read `no_answer`, so
  an expired login read "no answer" (second review round). While an older
  reading still serves, `unread` names a later fetch's failure, and the
  page adds it to the stale reason.
- **Re-register on change, percentages rounded to 0.1.** The summary goes
  with `register_client`, which otherwise runs every 6 hours; the round
  re-registers when the summary (its `at` aside) differs. Rounding keeps a
  linearly paced allowance from changing every round.
- **Owner and admin only.** `list_clients` is open to anyone who sees a
  project the client leads, which can be another customer's member; the
  budget is absent for them, with no hint. The lead narrowed it in the
  second review: a job's worker token (`refuse_job_worker` in `model.rs`)
  and a held actor do not get it, even the owner's own. The web UI reads
  as an admin viewer without sign-in, like every page; with sign-in,
  `/accounts` reads as the signed-in person.
- **Stale is marked, not hidden**: client unseen 5+ minutes, window reset
  since the reading, or the reading older than 15 minutes
  (`READING_STALE_MINUTES`, three cache windows).
- **A bad summary refuses the registration** rather than being dropped, as
  oversized `facts` already is. The client validates first: a worker or
  project name out of bounds is left out of its entry's routes, and an
  entry whose own name is, or past 32, is left out whole; `left_out`
  counts both, the page shows the counts, and the client logs what it
  left out once per change. The first round dropped the whole entry for
  one long worker name, with a log line every round.

## Ruled out

- **Classifying the error by its text.** Fragile against wording changes;
  the reason is tagged where the error is made instead.
- **A separate `report_budget` tool.** It would need its own auth and
  liveness rules; `register_client` already carries per-client state and
  is what `list_clients` reads. Reopen if the summary needs a cadence the
  registration cannot give.
- **Clients with no lead projects.** `/accounts` lists clients through
  `list_clients`, per project, as `/leads` does, and the round registers
  only with `[leads]` enabled; a machine that runs only workers is not
  listed. Reopen if the owner wants those machines on the page.

## Known limits

- **The cache is the service's own.** A `dispatch` from an agent session
  runs in the stdio MCP client, another process with its own `Budget`, so
  its readings never reach the service's summary: a subscription that
  only such workers use usually reads "not read yet". AB-6305 is filed to
  share the readings.
- **Machines that run only workers are not listed.** The round registers
  only with `[leads]` enabled (see Ruled out).
- **No navigation tab.** The link on `/leads` is what the owner asked for.

## Verification

On the branch, 2027-01-01 (main at 63afbb90):

- `cargo test -p autobahn-types --lib budget`: 2 passed.
- `cargo test -p autobahn-client --lib -- budget leads`: 276 passed,
  among them the five of `leads::accounts`, one of which asserts the
  serialized form carries no path, email, token or error text.
- `cargo test -p autobahn-server --test clients --test mcp --test web
  --test web_login --test memory_schema`: 17, 13, 109 (1 ignored), 27 and
  14 passed.
- `cargo clippy --locked --workspace --all-targets -- -D warnings`: clean.
- `npm run ci` in `web/`: exit 0, web-dist matches the source.

After the second review round, 2027-01-01 (commits f2f042b0 to the
journal's own commit):

- `cargo test -p autobahn-types -p autobahn-client --lib -- budget leads`:
  288 and 2 passed, among them the new tests of `leads::accounts` (the
  unread reason after a reset, with and without a failure; a failing read
  while the old reading serves; a long name) and of `leads::tests`
  (registering again on a changed summary; a project turned off here).
- `cargo test -p autobahn-server --test clients --test web -- budget
  accounts`: 4 and 2 passed (a job's worker token, a held actor, an
  unreadable stored summary; the reset-since stale rule, share 0, the
  failed read in the stale reason, the left-out counts).
- `cargo test -p autobahn-server --test mcp --test web_login --test
  memory_schema -- client budget accounts rollback`: 1, 2 and 1 passed.
- `npm run ci` in `web/`: exit 0, 353 tests, web-dist matches the source.
- The page seen in headless Chromium at 1400 and 480 px on the
  `seed_ui_fixture` database, which now has a second client with every
  badge, a share of 0 and a stale reading.
- `.autobahn/pre-handoff`: ok.
