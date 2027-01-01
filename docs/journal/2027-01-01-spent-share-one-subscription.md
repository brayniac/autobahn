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
   a spent account kept launching leads that stopped at the limit.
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
  resets T); automatic work on it is paused until the reset"). Under 100%
  it is `Unlimited { unread: None }`, with no pacing or burn window. A
  failed read or a reading of a window that has reset is
  `Unlimited { unread: Some(reason) }`: not paused, and said. A vendor with
  no usage reader is `Ungated`: never paused.
- `budget.rs`: a cached reading serves failed reads until its reset, as
  before, and for one hour (`UNDATED_TTL`) when it names no reset.
- `leads/mod.rs`: `Over::Limit` raises the `spent` notice, which expires at
  the reset. An unread share of 1 raises the `unknown` notice with a text
  of its own ("… could not be read: …; its automatic_share is 1, so
  automatic work is not paused"); `leads/cli.rs` prints the same in the
  budget line. `dispatch.rs` (`budget_warning`) warns for both, and the
  dispatch proceeds, as for every other standing.
- `leads/preflight.rs`: `usage_limit_banner` finds Claude Code's own limit
  lines in the last 20 lines of the pane: a line that starts, at an indent
  of at most 2 columns, with `⎿` and "You've hit your weekly limit" (or
  session, usage, monthly spend, or no kind; a straight or a curly
  apostrophe), or with `⚠` or `∷` and "Usage limit reached ·". The
  sentence after `⎿` must go on with "· resets …" or "· /usage-credits …",
  or have a `⚠` or `∷` line on the pane with it. The `⎿` line is the one
  quoted.
- `leads/mod.rs`, the claim deadline: the pane is scanned for the banner
  first. With it, the kill's reason is "subscription X's usage limit was
  hit: the session's pane shows "…", and it did not claim the lead lease
  within N minutes of its launch", and `Ended.limit` (new,
  `leads/state.rs`) is set. The MCP-tools wording stays only as the
  fallback when neither the banner nor an unknown dialog is seen.
- `leads/mod.rs`, `finish`: a limit death adds to `Deaths.limit_count`
  (new), not to `Deaths.count`, and backs off by `backoff(limit_count)`.
  From the second in a row the `usage-limit` notice names the subscription.
  From the fifth, it is counted as well if the account reads under 90%.
  `decide.rs` and `leads` say what a backoff follows; `leads` prints it
  only while it lasts, also with a count of 0.
- README.md, `docs/design.md` and the config reference describe a share of
  1, the banner, the uncounted death and its bound, and the notices.

## Decisions

- **Share 1 fails open on an unreadable usage, and says so.** A fractional
  share fails closed (AB-3693) because the share could not be enforced
  otherwise. A share of 1 sets no limit below the account's own, so an
  unreadable usage leaves nothing to enforce, and failing closed would stop
  every share-1 client whose login the budget cannot read. It is often just
  an expired token that the launched CLI refreshes. The banner check in the
  kill path covers a spent account the budget cannot read. Reopen if
  share-1 clients are seen launching into a spent account the budget could
  not read, at more than the cost below.
- **The threshold is 100% of the account, not a pace.** The task asks
  that a share of 1 mean "use all of it"; pacing it would pause share-1
  work early in the week, which no one asked for.
- **An account with paid extra usage is paused at 100% too.** Such an
  account may go on past its weekly limit at a price. Automatic work should
  not start spending extra money by itself, and the budget does not read
  whether extra usage is on. So no text here says that no model call can be
  made, only that the limit is used up, until the reset. Reopen if an owner
  asks for automatic work on extra usage: that is a key of its own with a
  spending limit, not a share of 1.
- **A new `Over::Limit` rather than `Over::Spent`.** `dispatch` tells a
  spent share "draws on the share reserved for interactive use", which is
  wrong when the whole account is spent. The notice reuses the `spent`
  kind, so readers of notices see no new kind.
- **The scan matches the CLI's own lines, by mark and indent.** The first
  version looked for the words anywhere in a line, so a lead's sentence, a
  tool's rate limit or a diff matched, and such a lead was never counted
  and never halted. The lines are those on an incident's pane; the other
  limit kinds are whole sentences in the 2.1.358 binary. Not matched: the
  fast mode limit, which stops no session, and a limit of one model ("You've
  hit your <model> limit · resets <time>", seen in headless jobs,
  `2026-12-30-worker-result-error-in-job-error.md`): no lead's pane has
  shown it, and the weekly reading does not show it. Such a death counts as
  before unless the `⚠` or `∷` line is on the pane too. Reopen for those when
  a lead's pane shows one.
- **What can still match.** A tool result whose first line starts with the
  sentence and its reset part, since the CLI draws it after the same `⎿`
  (for example a search that prints exactly that line, or the bare
  sentence while a footer is quoted too). Also a lead's own text that
  prints a marked line at the 2-column indent of its prose. Both need the
  text in the last 20 lines at the claim deadline of a lead that never
  claimed its lease. The bound below is for them.
- **A limit death backs off on its own count, and the fifth in a row can
  be counted.** The backoffs after four (30 minutes, 1, 2 and 4 hours) are
  7.5 hours, longer than the subscription's 5-hour window. So the fifth
  cannot be the same spent window, and no time has to be recorded: a count
  is enough. If the account then also reads under 90% of its weekly limit,
  the banner is likely false and the death is counted. The backoff stays at
  4 hours after that, so three counted deaths are not three looks at one
  window. 90% rather than 100%: the reading is up to 5 minutes old and may
  be rounded. A cached reading that only stands in for a failed read is not
  used: the account may have been spent since. The costs, in launches:

  | Case | Launches | Result |
  | --- | --- | --- |
  | A broken lead with a false banner, account under 90% | 7, over about 16 hours (more if the daily cap comes first) | halt and owner question, notice from the 2nd |
  | A spent 5-hour window | at most 4 | never counted; the next lead runs, up to 4 hours after the window's reset |
  | A spent account the budget reads | 0 after the reading | paused until the reset |
  | An account that cannot be read or is at 90% or more, or a lead that runs under no subscription | 4, then one every 4 hours | never counted, the notice stays |

  A stop that lasts while the weekly reading is under 90%, such as a spent
  monthly spend limit, reaches the halt too; an owner has to act on it.

  Reopen if a project is halted whose 5-hour window was spent at each of
  the last three launches, or if the 4-hour wait after a window's reset is
  too long.
- **The notice is per project, not per subscription.** The count and the
  next launch are the project's, and its text names the subscription.
- **A cached reading with no reset serves failed reads for one hour.**
  Without a bound, a cached 100% paused automatic work for good while the
  reads failed. An hour is twelve refreshes, longer than a passing outage,
  and short beside the week. After it the usage is unread: a share of 1 is
  not paused, and a fractional share fails closed as it does with no
  reading.
- **Fractional shares are otherwise unchanged.** At 100% they already
  paused with the "automatic share … is spent (100.0% of the account's
  weekly limit used; resets T)" message.

## Limits

- The budget does not read the 5-hour window, so at any share a spent one
  does not stop a launch. The leads launched into it die at the banner; the
  backoff on `limit_count` keeps that to at most 4 launches a project.

## Ruled out

- Reading the login check (`leads check`, `preflight::tools`) at the kill
  to decide the wording: the banner is the specific cause the incident
  needed, and the MCP-tools line is kept as the fallback the acceptance
  criteria allow ("or no more specific cause was found"). Reopen if a
  kill with the fallback wording is seen with the login check passing and
  another cause on the pane.
- A fleet-level detector for many unclaimed-lease deaths across projects
  within minutes: not this change, and nobody's yet (see Left to do).
- Recording the time of the first limit death, to compare it with a 5-hour
  window: the count gives the same bound through the backoffs, and a day
  without demand between two deaths does not make the second one counted.

## Verification

First version, at 92f93bc7: `cargo test --locked --workspace
--no-fail-fast` passed but for two wall-clock checks in code this change
does not touch, on a host at a load of about 100 on 8 cores
(`sandbox_run.rs` `exit_status_and_signals_pass_through` and researcher
`write.rs` `a_serve_that_never_answers_fails_the_write_after_retry_for`).

After the review fixes the whole workspace was not run again. Run:

- `cargo test --locked -p autobahn-client --lib -- budget leads config`:
  314 passed, `dispatch.rs`'s budget warning test among them.
- `cargo clippy --locked -p autobahn-client --all-targets -- -D warnings`
  and `cargo fmt --all -- --check`: clean.
- `cargo test --locked -p autobahn-client --test leads` (3 passed, in a
  real tmux), and of `--test dispatch` the two budget tests and four others
  that the name filter took: 6 passed.

The tests, each seen to fail with its part of the change undone (29 undos):

- `budget.rs`: `share_one_pauses_only_when_the_account_is_spent`,
  `share_zero_always_pauses_and_an_unread_share_one_does_not`,
  `a_cached_spent_account_pauses_share_one_until_its_reset`,
  `a_cached_reading_with_no_reset_serves_for_a_bounded_time`,
  `another_vendor_is_never_metered_with_a_claude_login`.
- `leads/tests.rs`, the deaths:
  `a_lead_killed_at_its_usage_limit_names_it_and_is_not_counted` (and the
  wait's text in `leads` at a count of 0),
  `a_lead_with_a_false_limit_banner_reaches_the_halt` (7 launches),
  `a_spent_five_hour_window_never_reaches_the_halt` (4 launches, then a
  lead that works),
  `limit_deaths_on_a_spent_or_unreadable_account_are_never_counted`,
  `a_limit_death_keeps_the_count_and_a_longer_backoff`,
  `a_limit_banner_beside_a_dialog_is_a_limit_death`.
- `leads/tests.rs`, the scan:
  `the_usage_limit_banner_is_read_from_the_clis_own_lines`, with a lead's
  sentence, a tool's rate limit, a diff, a source and a doc line, a later
  line of a tool result and a warning at 90% as lines that do not match.
- `leads/tests.rs` `share_one_pauses_only_when_the_account_is_spent`: the
  notice and the budget line of a spent, an unread and a never-read share
  of 1.
- `leads/decide.rs`
  `backoff_doubles_to_four_hours_and_three_deaths_stop` and `dispatch.rs`
  `the_budget_warning_names_a_spent_and_an_unread_account`.

`the_uncounted_limit_deaths_outlast_a_five_hour_window` holds the constant
against the backoffs; it was not undone.

## Left to do

- A detector for many unclaimed-lease deaths across projects within
  minutes, which is one fault of the client or the subscription rather than
  one per project. AB-4879 (PR #360) shipped four server-side detectors
  (`docs/stuck-scan.md`), and AB-6201 holds three client-side ones (an
  inert session, a session without a process, a stale notice). Neither
  covers this, and no task is filed for it.
