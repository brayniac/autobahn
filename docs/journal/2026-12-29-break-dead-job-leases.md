---
status: shipped
opened: 2026-12-29
updated: 2027-01-01
task: AB-3995
branch: task/ab-3995
prs: []
---
# Dispatch breaks the lease of a job that recorded its failed attempt

## Goal

From the night's stall inventory (owner feedback 2026-12-29, that work
always seemed to be stuck somewhere): four tasks each sat un-redispatchable
for up to an hour because a failed job's supervisor skipped its release — it
wrongly believed its lease was lost (AB-3841,
`docs/journal/2026-12-29-lease-loss-from-the-lease.md`) — and the lease
then had to rot to its 60-minute expiry. AB-3841 fixes that misdiagnosis;
this change makes the class impossible: a lease whose holder has formally
declared failure protects nothing, so a new dispatch takes it over at once.

## What shipped

- Server: `ClaimOptions` gains `over_failed_job`
  (`crates/autobahn-server/src/service/tasks.rs`), exposed as the MCP
  `claim_task` argument of the same name
  (`crates/autobahn-server/src/mcp.rs`). Inside the claim's write
  transaction, before any group check, when the named job holds the live
  lease (`Task::lease_job()`) and the newest attempt at the task with that
  job id *and recorded by the lease's actor* (by `created_at`, then rowid)
  has outcome `failed`, the lease is broken: the task goes back to the
  state its claim took it from, as the sweeper does (`review` keeps its
  assignee, anything else goes to `ready` unassigned), a `lease_broken`
  event records holder, job, `attempt_id`, `state`, `to` and the claiming
  agent, `after_lease_cleared` runs (a pending abandon is applied), and
  the task is read again. Then the claim's usual checks and the claim run
  on the fresh row, so its `task_claimed` records the right `from_state`.
  Any other case (job not the holder, lease expired, no attempt, newest
  attempt `succeeded`, attempt recorded by another actor) breaks nothing
  and falls through to the unchanged refusals. A claim refused after the
  break rolls it back with the transaction, and the loser of two racing
  claims reads the winner's fresh lease and is refused.
- Server: task reads carry `in_progress_from` while the task is
  `in_progress` (`crates/autobahn-server/src/model.rs`, `TASK_SELECT`).
  Corrected 2027-01-01 (AB-4160): only the full task row carries it
  (`get_task`, `claim_task`, `log_progress`, `release_task`, the REST API,
  and `search_tasks` and `project_brief` with `detail: "full"`);
  `TaskBrief` and `TaskAck` (`crates/autobahn-server/src/brief.rs`) do not.
- Server: `lease_broken` closes a lease interval in `task_spans`
  (`crates/autobahn-server/src/service/accounting.rs`) and is reported by
  `catch_up` (`CATCH_UP_KINDS`, `service/attention.rs`).
- Client: `dispatch` step 4 (`crates/autobahn-client/src/dispatch.rs`) no
  longer refuses every `lease_holder` outright. When the lease's
  `lease_session_id` has a job id's form and `list_attempts` shows that
  job's newest attempt at the task failed (`dead_lease`), the claim is
  sent with `over_failed_job` and the job's `prior_state` is the task's
  `in_progress_from`, so a failure of the new job sends the task where an
  expiry would have; the takeover is noted in the client log and in the
  job's warnings, naming the dead job and the attempt. Any other lease is
  refused with the same "is leased by … once released" message as before.
- Client: a group's resume pass (`resume_group`,
  `crates/autobahn-client/src/groups.rs`) no longer waits on a lease that
  `dead_lease` finds dead; the next slot's dispatch breaks it.
- docs/design.md: "Task leases", the Dispatch policy list, the lease
  interval rule and the `catch_up` kinds; CHANGELOG entry.

Tests:

- `crates/autobahn-server/tests/service.rs`:
  `a_claim_naming_a_failed_jobs_lease_breaks_it` (event order
  `attempt_recorded`, `lease_broken`, `task_claimed`; data names job,
  attempt, holder), `a_lease_without_a_failed_attempt_is_not_broken` (no
  attempt, another job of the same actor, a succeeded attempt, a job that
  is not the holder — all the old conflicts, no `lease_broken`),
  `a_failed_attempt_by_another_actor_does_not_break_the_lease` (another
  person's and a held actor's failed attempt naming the live job),
  `a_broken_lease_restores_the_state_the_dead_job_claimed_from` (a review
  task: `to` is `review`, the claim's `from_state` is `review`, and after
  the new lease expires the task is in review, assigned),
  `a_broken_lease_of_a_ready_task_claims_from_ready`,
  `two_claims_over_one_dead_lease_break_it_once` (`tokio::join!`, exactly
  one winner and one `lease_broken`),
  `a_canceled_jobs_lease_is_breakable_the_same_way` (a canceled worker's
  attempt is `failed` with error "canceled"),
  `an_expired_dead_lease_is_taken_without_a_break`.
- `crates/autobahn-server/tests/groups.rs`:
  `the_next_slot_breaks_a_failed_slots_dead_lease`,
  `a_refused_claim_does_not_keep_its_break` (a claim of the ended slot 0
  and a claim without the group, both refused after the break; the lease
  and the state are unchanged and no `lease_broken` is recorded),
  `breaking_a_dead_lease_applies_a_pending_abandon`.
- `crates/autobahn-server/src/service/accounting.rs`:
  `a_broken_lease_ends_its_interval` (two intervals, split at the break).
- `crates/autobahn-client/tests/dispatch.rs`:
  `a_dispatch_breaks_the_lease_of_a_job_with_a_failed_attempt` (staged
  dead lease with a failure handoff; the dispatch succeeds at once, the
  new job's prompt carries the failure handoff, the history shows the
  break before the new claim, the job's warnings name the takeover),
  `a_dispatch_leaves_the_lease_of_a_job_without_a_failed_attempt`
  (refused exactly as today, with and without a succeeded attempt),
  `concurrent_dispatches_break_a_dead_lease_exactly_once` (two
  dispatchers on one state directory; one wins, the other gets the
  normal "already has a" refusal, one `lease_broken`),
  `a_failed_job_over_a_broken_lease_returns_a_review_task_to_review`.
- `crates/autobahn-client/tests/supervisor/groups.rs`:
  `the_pass_starts_the_next_slot_over_a_failed_slots_dead_lease` (slot 0
  fails, its lease is put back as a skipped release leaves it, and the
  pass dispatches slot 1 at once).

Verification: `cargo test --locked --workspace` and
`.autobahn/pre-handoff`.

## Decisions

- Verify on the server, inside the claim's transaction, not only in the
  client: the client's `list_attempts` read is stale by the time the
  claim lands, and two machines can dispatch at once. The client-side
  check exists only to keep the old refusal message (and skip the claim
  round trip) when the lease is not breakable.
- Eligibility is "the holding job's newest attempt at this task has
  outcome `failed`". No "after the claim" timestamp comparison: a job id
  names one dispatch, which claims once and records its one attempt only
  at its end, so an attempt with the lease's job id postdates the claim
  by construction. A canceled worker's attempt is recorded as `failed`
  (`AttemptOutcome` has only `succeeded` and `failed`,
  `crates/autobahn-client/src/supervisor.rs` `new_attempt`), so a
  canceled job's lease is breakable by the same rule; a job canceled
  before any worker ran records no attempt and its lease is *not*
  breakable — only a recorded terminal outcome qualifies, per the task.
- The evidence must come from the lease's own holder: the attempt query
  binds `actor_id` to the lease's actor. `record_attempt`
  (`service/training.rs`) lets any actor that once claimed the task
  record an attempt naming any job, so without the check a held actor
  refused by `release_task force` could record a failed attempt naming
  another actor's live job and take its lease. Once the evidence is
  there, any actor that may claim the task may break the lease.
- The break restores the state as the sweeper does, before the claim.
  Without it the claim recorded `from_state: in_progress`, the client read
  `in_progress` as `prior_state`, and a task the dead job claimed from
  `review` ended in `ready`, unassigned, when the new job failed too;
  after an expiry it ends in `review`, assigned. The client takes the
  origin from the new `in_progress_from` field rather than from the claim
  response, so the job's state file is right from its first write.
- The break runs before the group checks and calls
  `after_lease_cleared`, which every lease-clearing transaction runs:
  otherwise `check_slot_claim` refused every slot claim on a leased task,
  and an `abandoning` group never saw its lease clear. Attempt groups are
  included because a group waits just as long on a dead lease.
- A new `lease_broken` event kind rather than a `task_released`: the
  break is followed in the same transaction by the new `task_claimed`,
  and readers that care about lease intervals list it explicitly
  (`task_spans`, `catch_up`). In `task_spans` a claim while an interval
  is open continues that interval, so without `lease_broken` among the
  closing kinds the dead job and the new one would read as one span.
- A job canceled before its worker ran records no attempt, and its lease
  is not breakable. Accepted: such a job's supervisor releases the task
  itself, and the expiry stays the backstop.
- The break clears `lease_suppress_memories` like a release, not like
  the sweeper: the new claim decides its own suppression.
- A claim over a broken lease by the lease's own actor records
  `task_claimed`, not `lease_renewed`: the dead job's stretch ended with
  its attempt.
- An expired lease is taken by the normal claim path even when
  `over_failed_job` names it: no event, nothing new to verify.

## Ruled out

- Breaking on the lease's age or on the holder's silence: the 15-minute
  retry window in the release path is normal operation, and the
  60-minute expiry stays the backstop for a hard-killed supervisor (the
  only case that should wait out a clock). Reopen only with a new
  recorded terminal signal, not a timer.
- A separate "break lease" endpoint: two dispatches could then both
  break and race the follow-up claim; the claim variant is atomic by
  construction (AB-3660's session-scoped semantics are the base).
- Passing `over_failed_job` unconditionally from dispatch and dropping
  the client-side `dead_lease` check: the acceptance asks that a
  non-breakable lease refuse "exactly as today", and the server's
  `job_lease_conflict`/`foreign_lease` wording differs from dispatch's
  "is leased by … once released".

## Limits

- The new job runs from the failure handoff only if one was written. When
  the release was refused, the supervisor records the failed attempt
  without a failure handoff, and the new job starts from the older
  handoff, as after an expiry today.
- An `abandoning` group's dead lease is broken only by a claim, which a
  group's resume pass does not make for a group that is not `open`; a
  plain dispatch of the task breaks it and applies the abandon. Otherwise
  the expiry ends it, as before.

## Left to do

- Nothing for this task. Lead leases are untouched by design.

## How to verify

```sh
cargo test --locked -p autobahn-server --test service -- lease
cargo test --locked -p autobahn-server --test groups -- dead_lease break
cargo test --locked -p autobahn-server --lib -- a_broken_lease_ends
cargo test --locked -p autobahn-client --test dispatch -- lease
cargo test --locked -p autobahn-client --test supervisor -- dead_lease
```
