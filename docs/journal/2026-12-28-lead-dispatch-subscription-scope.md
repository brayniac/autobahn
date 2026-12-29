---
status: shipped
opened: 2026-12-28
updated: 2026-12-29
task: AB-3126
branch: task/ab-3126
prs: []
---
# An unattended lead's dispatch is confined to its own subscription or local workers

## Goal

Owner decision 2026-12-27, a follow-on to AB-2514
(`docs/journal/2026-12-27-automatic-work-budget.md`) that shapes AB-3041:
a lead session may dispatch only workers that name the lead's own
`[subscriptions]` entry, so the lead, its reviewer subagents and its
workers burn one subscription, or workers that bill no subscription
(local models through the gateway). The rule is "self, or local", strictly
the same entry and not the same vendor. Enforcement, same date: hard for
unattended leads, a warning for any other caller. This task is the named
prerequisite for enabling the leads service unattended on the owner's
Linux machine.

## What shipped

`crates/autobahn-client`:

- `src/dispatch/scope.rs` (new): `check(cfg, env, worker, w)` returns
  `Allowed`, `Warn` or `Refuse`. The caller is an unattended lead when
  `env` has `AUTOBAHN_LEAD_UNATTENDED=1`; its subscription is
  `AUTOBAHN_LEAD_SUBSCRIPTION`. Any other caller's is `[leads]
  subscription`, and with none it is never warned. Allowed: `billing =
  "local"`, or a subscription-billed worker whose `subscription` equals the
  caller's.
- `src/dispatch.rs`: `dispatch_with` refuses (`Refusal`) right after
  `check_dispatch`, before the claim and before a role's tokens are minted;
  `dispatch_job` pushes the warning onto the job's warnings beside the
  budget's, so it is in `state.json` too.
- `src/groups.rs`: `check_group_worker` refuses, so `dispatch_group` and
  `add_slots` refuse a group before it is made. `start_slot` refuses a slot
  the caller's scope refuses with nothing written to the group file, and
  `resume_group` reports such a slot `Waiting`, so an unattended lead's
  client never stops another session's group.
- `src/experiment.rs`: `Backend::out_of_scope` (the live one is
  `Dispatcher::scope_refusal`); `resume` reports a refused task
  `OutOfScope` before counting a try, so a lead's passes cannot use up
  `MAX_TRIES` for the service or an attended client.
- `scripts/connect-agent`: Codex's `env_vars` lists both `AUTOBAHN_LEAD_`
  variables, since Codex passes a stdio server only those listed.
- `src/leads/mod.rs`, `src/leads/state.rs`: the launch passes `[leads]
  subscription` into the session's environment as
  `AUTOBAHN_LEAD_SUBSCRIPTION` (empty for none) and records it as
  `Current.subscription` in `current.json`.

Docs: docs/design.md, "A lead's dispatch is confined to its own
subscription (AB-3126)" and the launch's environment list; CHANGELOG.md.

Verification: `cargo test --locked -p autobahn-client` passes.
`tests/dispatch.rs`
`an_unattended_lead_is_refused_a_worker_on_another_subscription` covers
the three acceptance cases (refused naming both subscriptions and the task
left ready and unclaimed; a local worker runs; another caller warns and
runs). Each of its assertions was checked to fail with the enforcement
removed: the refusal replaced by `Allowed` (fails at the `unwrap_err`),
the warning replaced by `Allowed` (fails at the warning assertion), and
local workers made off-subscription (fails at the local dispatch).
`src/dispatch/scope.rs` unit tests cover API-billed and unnamed workers, a
lead launched under none and `AUTOBAHN_LEAD_UNATTENDED=0`;
`src/leads/tests.rs` `a_launch_records_the_subscription_it_was_launched_under`
covers the launch record.

Review round 1 (T2, reject) found that every MCP client runs the group
and experiment resume passes (`src/main.rs` spawns
`resume_configured_every`), so an unattended lead's client turned the
refusal into a `stopped` written into an attended session's group file
and into tries counted against a parked task; that Codex leads failed
open; and that nothing tested the group refusal. Fixed in the follow-up
commit. Tests, each checked to fail with its check removed:
`tests/supervisor/groups.rs`
`a_leads_pass_leaves_a_slot_off_its_subscription_for_another_client`
and
`an_unattended_leads_group_off_its_subscription_is_refused_before_it_is_made`;
`src/experiment.rs` `a_pass_out_of_scope_counts_no_try`.

## Decisions

- **The lead's subscription comes from its launch, through the session's
  environment.** The task asks that the launch record the subscription
  and `dispatch` read that, so a per-launch choice (AB-3041) works. The
  client's MCP server is started by the lead's agent and sees the tmux
  session's environment when the agent passes it to stdio MCP servers, the
  same channel `CLAUDE_CODE_SESSION_ID` already reaches it by
  (`Dispatcher::dispatcher_id`, `src/dispatch.rs`). Claude Code and pi pass
  it (docs/design.md, "Headless-worker guard"); Codex passes only a
  server's `env_vars`, which `scripts/connect-agent codex` now fills, and a
  Codex profile connected earlier needs the script re-run; agy is not
  verified. The check fails open: a client that does not see the variable
  treats its lead as attended and warns. The `current.json` copy is the
  record for people and later tools; `dispatch` does not read it, because
  the MCP server's state directory need not be the service's. Reopen if a
  harness used for unattended leads is found not to pass the variables.
- **Launched under no subscription means local only.** An unattended lead
  with an empty `AUTOBAHN_LEAD_SUBSCRIPTION` (no `[leads] subscription`,
  or a launch by an older client) is refused every non-local worker. The
  strict reading: nothing shows the worker bills the lead's subscription.
- **API-billed and unnamed subscription workers are outside the rule.** The
  rule is "self, or local"; an API worker bills money, not the lead's
  subscription, and a subscription worker with no `subscription` key is not
  known to bill the lead's. Reopen if the owner wants API workers treated
  as "bills no subscription" (the task's wording "workers that bill no
  subscription" could be read that way; its matrix says self or local).
- **Other callers are compared with `[leads] subscription`, or not at
  all.** An attended session or the owner by hand has no launch record;
  `[leads] subscription` is the one login per profile today. Without it
  there is no subscription to call the caller's own, and warning on every
  subscription worker would add noise to configs that have not adopted
  `[subscriptions]`.
- **Refused before the claim.** The error is the record: the task is left
  as it was, no job exists, and the lead's handoff can quote the error.
- **Not a security boundary.** An unattended lead could unset the variable
  in a shell it starts; the check keeps a well-behaved lead inside the
  rule, as the budget's pause does.

## Review follow-up (AB-3659)

The round-2 review of PR #291 accepted the change with five non-blocking
gaps, closed in `task/ab-3659`:

- Three tests, each failing with its guard removed:
  `a_leads_explicit_dispatch_of_a_slot_off_its_subscription_is_refused`
  (the scope check in `start_slot` removed),
  `a_refused_explicit_slot_dispatch_keeps_the_stopped_marker` (the clear
  moved back before the check), and
  `the_experiment_live_backend_asks_the_dispatchers_scope` (`Live::out_of_scope`
  returning `None`), all in `crates/autobahn-client/tests/supervisor/groups.rs`.
- `dispatch_slot` cleared `stopped` before `start_slot` could refuse, so a
  lead's refused dispatch erased a genuine stop (found by reading, not
  reproduced). The clear now happens in `start_slot` after the scope check
  (`clear_stop`), and in `dispatch_next`'s already-running return. A
  pre-check in `dispatch_slot` was rejected: it would leave the check in
  `start_slot` reachable only by a config change mid-call, so no test could
  kill its mutation.
- `docs/design.md` names the three `env_vars`; `scripts/test-connect-agent`
  asserts the list from a successful codex run.

## Review follow-up (AB-3772)

The AB-3659 review (attempt 01a2bee4-30e7) found the same clear-before-check
bug on a path AB-3659 did not touch: `dispatch_group`'s interrupted-repeat
path — a repeated `dispatch(task, workers, ...)` with identical arguments
over an existing group file — cleared `g.stopped` unconditionally and
returned through `dispatch_next(..., false)`, so a scope-refused repeat
erased a genuine stop and the next attended pass retried instead of
stopping. Fixed in `task/ab-3772` the AB-3659 way: the unconditional clear
is removed and the repeat calls `dispatch_next(..., clear_stop: true)`, so
`start_slot` clears the stop after its scope check. A pre-check in
`dispatch_group` was rejected for the same reason as in `dispatch_slot`
(above); re-recording the stop on refusal was rejected as racy duplicate
state. Test:
`a_refused_interrupted_repeat_group_dispatch_keeps_the_stopped_marker`
(`crates/autobahn-client/tests/supervisor/groups.rs`), checked to fail with
the guard removed (the clear moved back before `dispatch_next`, which then
gets `clear_stop: false`).

The same review noted that `dispatch_next`'s already-running early return
clears `stopped` with no scope check. Judged in the code and left as is: it
needs a cross-client race (a stop recorded while a job of the group is
running), `dispatch_slot` had the same exposure before AB-3659 and keeps
it, and no slot is being started there, so there is no one worker to
scope-check — sharing the fix needs its own design. Reopen if a lead's
repeat is seen erasing a stop through that return in practice.

The review of AB-3772 found the same clear before the check in `add_slots`,
which checks only the workers being added while `dispatch_next` can start an
older slot.

## Review follow-up (AB-3982)

The fix for that third path, in `task/ab-3982`: `add_slots` no longer runs
`g.stopped = None` after `add_group_jobs` succeeds (it keeps `clear_pending`)
and calls `dispatch_next(..., clear_stop: true)`, so `start_slot` clears the
stop after its scope check of the slot it actually starts. `add_slots` still
checks only the added workers, which is right for what it adds; the older
planned slot is checked where it starts. Tests, in
`crates/autobahn-client/tests/supervisor/groups.rs`:

- `adding_a_slot_whose_next_slot_is_refused_keeps_the_stopped_marker`: an
  attended group stopped on a changed task text, a planned slot on
  `account-b`, an unattended lead on `account-a` adds a local worker; the
  add is refused at the older slot and `stopped` stays. Fails with the old
  `g.stopped = None;` put back in the `add_slots` closure.
- `adding_a_slot_whose_next_slot_is_allowed_clears_the_stopped_marker`: a
  stop from a moved `origin`, a remote with the group's URL added, slots
  added; the stop is cleared.
- `an_allowed_repeat_group_dispatch_clears_the_stopped_marker`: the same
  setup, a repeated `dispatch_group`; the stop is cleared. Fails with
  `clear_stop: false` on the repeat's `dispatch_next` call.

`dispatch_next`'s already-running early return is unchanged, for the reason
given under AB-3772.

## Vendor terms (checked 2026-12-28)

The rule is deliberate policy, not forced in every cell by the terms:

- Google Antigravity, https://antigravity.google/terms (no date shown),
  section 6: it permits "calling it as a tool or subagent from another
  harness, using the Antigravity CLI in headless mode" with an unmodified
  harness, and prohibits "using entitlements or credentials (such as OAuth
  tokens) provided by the Antigravity service" outside the official
  runtime, "repurposing the Antigravity harness to act as a raw model
  proxy", and "sharing, pooling, or reselling individual entitlements
  across multiple users".
- Anthropic consumer terms, https://www.anthropic.com/legal/consumer-terms
  (effective Oct 8, 2025), section 3 prohibits accessing the services
  "through automated or non-human means, whether through a bot, script, or
  otherwise", except "via an Anthropic API Key or where we otherwise
  explicitly permit it"; section 2 prohibits sharing account credentials.
  No clause names OAuth or third-party harnesses; reading it as barring a
  third-party harness from subscription OAuth is the owner's conservative
  reading. The next item is Anthropic's statement about official `claude
  -p` on a plan.
- Anthropic support article 15036540, "Use the Claude Agent SDK with your
  Claude plan", https://support.claude.com/en/articles/15036540 (dated
  October 30, 2026 on the page): "when you're signed in with your Claude
  plan, the Claude Agent SDK and `claude -p` still draw from your
  subscription limits." So the separate headless credit pool did not take
  effect (settled 2026-12-28, AB-3041), and AB-2514's weekly percentage is
  the pool headless jobs drain.

## Ruled out

- **Identifying the lead by looking `AUTOBAHN_LEAD_SESSION` up in the
  leads state.** It needs the MCP server and the service to share a state
  directory, which nothing guarantees. Reopen if the environment proves
  unreliable.
- **Same-vendor instead of same-subscription.** The owner decided strictly
  same-subscription: two Anthropic accounts are two subscriptions.
- **Refusing attended callers too.** The owner decided warn, the shape of
  AB-2514's budget warning.
- **A warning in place of the refusal in the background passes.** The
  owner decided hard for unattended leads; a pass whose caller cannot run
  the work does nothing and leaves it for one that can.

## Left to do

- AB-3041: a per-launch choice of subscription sets
  `AUTOBAHN_LEAD_SUBSCRIPTION` from that choice instead of `[leads]
  subscription`; `dispatch` needs no change.
- Verify that agy passes its environment to stdio MCP servers before an
  agy lead runs unattended.
- The lead skills do not yet tell an unattended lead to pick only workers
  on its subscription from `list_workers`; it learns from the refusal.
  `list_workers` could mark the workers the caller may dispatch.
