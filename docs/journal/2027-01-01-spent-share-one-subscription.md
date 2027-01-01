---
status: shipped
opened: 2027-01-01
updated: 2027-01-01
task: AB-4996
branch: task/ab-4996
prs: []
---
# A spent subscription with automatic_share = 1 no longer churns lead launches

## Goal

On 2026-12-30 (from the task report) a subscription with
`automatic_share = 1` hit its weekly limit. Every automatic lead launched
after that showed only "You've hit your weekly limit · resets 8am (UTC)"
at its prompt, never claimed its lease, and was killed at the 3-minute
claim deadline. Each kill counted as a death, so projects backed off and
one reached the keeps-dying halt and asked its owner; about 40 launches
were spent across 10 or more projects in 20 minutes. Two defects:

1. `Budget::standing` in `crates/autobahn-client/src/budget.rs` returned
   `Standing::Unlimited` for a share of 1 without reading the usage
   (AB-2514's "1 never pauses", `2026-12-27-automatic-work-budget.md`), so
   a spent account kept launching leads that could make no model call.
2. The claim-deadline kill in `leads/mod.rs` (`watch`) said "a likely
   cause is a lead started without the autobahn MCP tools" (AB-4113)
   whenever the pane showed no unknown dialog, though the pane carried the
   usage-limit banner, and the death counted toward the halt.

## What shipped

`crates/autobahn-client`:

- `budget.rs`: a share of 1 goes to `Budget::whole_share`, which reads the
  usage as any other share does. At 100% or more it is
  `Standing::Over` with the new `Over::Limit`, whose message names the
  subscription, the percentage and the reset ("subscription X's account
  has hit its weekly limit (100.0% of the account's weekly limit used;
  resets T); its automatic_share is 1, but no model call can be made on it
  until the reset"). Under 100% it is `Unlimited`, with no pacing or burn
  window. A failed read, a reading of a window that has reset and a vendor
  other than claude stay `Unlimited`.
- `leads/mod.rs`: `Over::Limit` raises the `spent` notice, which expires at
  the reset. `dispatch.rs` warns that the job "is likely to make no model
  call until the reset" (a dispatch still warns and proceeds, as for every
  other over-budget case). `leads/cli.rs`: the `Unlimited` line now says
  automatic work "pauses only when the account's weekly limit is spent".
- `leads/preflight.rs`: `usage_limit_banner` finds the banner in the last
  20 lines of a Claude Code pane ("you've hit your … limit", "usage limit
  reached", or "limit reached" with "reset").
- `leads/mod.rs`, the claim deadline: the pane is scanned for the banner
  first. With it, the kill's reason is "subscription X's usage limit was
  hit: the session's pane shows "…", so it could make no model call and
  did not claim the lead lease within N minutes of its launch", and
  `Ended.limit` (new, `leads/state.rs`) is set. `finish` then does not add
  to `Deaths.count` or touch `at_prompt`; it only sets `next_ms` to at
  least one first-death backoff (30 minutes). `decide.rs` says "backing
  off after a session stopped at its subscription's usage limit" for a
  backoff with a count of 0. The MCP-tools wording stays only as the
  fallback when neither the banner nor an unknown dialog is seen.
- README.md and `docs/design.md`: the `automatic_share` comment says 1
  pauses only when the account is spent.

## Decisions

- **Share 1 fails open on an unreadable usage.** A fractional share fails
  closed (AB-3693) because the share could not be enforced otherwise. A
  share of 1 sets no limit below the account's own, so an unreadable
  usage leaves nothing to enforce, and failing closed would stop every
  share-1 client whose login the budget cannot read, including vendors
  with no usage reader. The banner check in the kill path covers a spent
  account the budget cannot read. Reopen if share-1 clients are seen
  launching into a spent account the budget could not read.
- **The threshold is 100% of the account, not a pace.** The task asks
  that a share of 1 mean "use all of it"; pacing it would pause share-1
  work early in the week, which no one asked for.
- **A new `Over::Limit` rather than `Over::Spent`.** `dispatch` tells a
  spent share "draws on the share reserved for interactive use", which is
  wrong when the whole account is spent. The notice reuses the `spent`
  kind, so readers of notices see no new kind.
- **A limit death still backs off.** Not counting it toward the halt is
  what the task asks; relaunching at once would spend a launch every
  `min_gap_minutes` against the same wall when the budget cannot read the
  account. One first-death backoff is kept, and an earlier, longer backoff
  is not shortened.
- **Fractional shares are unchanged.** At 100% they already paused with
  the "automatic share … is spent (100.0% of the account's weekly limit
  used; resets T)" message.

## Ruled out

- Reading the login check (`leads check`, `preflight::tools`) at the kill
  to decide the wording: the banner is the specific cause the incident
  needed, and the MCP-tools line is kept as the fallback the acceptance
  criteria allow ("or no more specific cause was found"). Reopen if a
  kill with the fallback wording is seen with the login check passing and
  another cause on the pane.
- A fleet-level detector for many unclaimed-lease deaths across projects
  within minutes: AB-4879's scope, not this change.

## Verification

- `budget.rs` tests `share_one_pauses_only_when_the_account_is_spent`
  (99% early in the week is `Unlimited`; 100% is `Over::Limit` naming the
  reset; a stale reading is `Unlimited`) and
  `share_zero_makes_no_read_and_share_one_does`.
- `leads/tests.rs`: `share_one_pauses_only_when_the_account_is_spent` (no
  launch at 100%, the `spent` notice and the budget line name the account
  and its reset; at 99% a launch; unreadable, a launch);
  `a_lead_killed_at_its_usage_limit_names_it_and_is_not_counted` (the
  reason names the subscription's limit and the banner, not the MCP tools;
  `Deaths.count` stays 0 over `MAX_DEATHS + 1` such kills and no owner
  question is raised); `the_usage_limit_banner_is_read_from_the_pane`.
- `.autobahn/pre-handoff` at 92f93bc7: `pre-handoff: ok`.
- `cargo test --locked --workspace --no-fail-fast` at 92f93bc7, on a host
  at a load average of about 100 on 8 cores: every test passed but two
  wall-clock checks in code this change does not touch, which failed
  again when run alone under the same load:
  `sandbox_run.rs` `exit_status_and_signals_pass_through` (exit 143, not
  9: SIGTERM landed before the shell's trap, 500 ms after the spawn) and
  researcher `write.rs`
  `a_serve_that_never_answers_fails_the_write_after_retry_for` (took 2.6 s
  against a 2.3 s bound). autobahn-client's unit tests: 745 passed.

## Left to do

- AB-4879: treat N unclaimed-lease deaths across M projects within
  minutes as a fleet-level signal.
