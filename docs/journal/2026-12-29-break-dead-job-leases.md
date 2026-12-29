---
status: shipped
opened: 2026-12-29
updated: 2026-12-29
task: AB-3995
branch: task/ab-3995
prs: []
---
# Dispatch breaks the lease of a job that recorded its failed attempt

## Goal

From the night's stall inventory (owner feedback 2026-12-29, "It feels like
something is always stuck and not moving"): four tasks each sat
un-redispatchable for up to an hour because a failed job's supervisor
skipped its release — it wrongly believed its lease was lost (AB-3841,
`docs/journal/2026-12-29-lease-loss-from-the-lease.md`) — and the lease
then had to rot to its 60-minute expiry. AB-3841 fixes that misdiagnosis;
this change makes the class impossible: a lease whose holder has formally
declared failure protects nothing, so a new dispatch takes it over at once.

## What shipped

- Server: `ClaimOptions` gains `over_failed_job`
  (`crates/autobahn-server/src/service/tasks.rs`), exposed as the MCP
  `claim_task` argument of the same name
  (`crates/autobahn-server/src/mcp.rs`). Inside the claim's write
  transaction, when the named job holds the live lease
  (`Task::lease_job()`) and its newest attempt at the task (by
  `created_at`, then rowid) has outcome `failed`, the lease is cleared, a
  `lease_broken` event is recorded — holder, job, `attempt_id`, the
  claiming agent — and the claim proceeds as on a free task. Any other
  case (job not the holder, lease expired, no attempt, newest attempt
  `succeeded`) breaks nothing and falls through to the unchanged refusals
  (`job_lease_conflict`, `foreign_lease`). The one transaction is what
  makes two racing dispatches safe: the loser's claim reads the winner's
  fresh lease and is refused.
- Client: `dispatch` step 4 (`crates/autobahn-client/src/dispatch.rs`) no
  longer refuses every `lease_holder` outright. When the lease's
  `lease_session_id` has a job id's form and `list_attempts` shows that
  job's newest attempt at the task failed (`dead_lease`), the claim is
  sent with `over_failed_job`; the takeover is noted in the client log
  and in the job's warnings, naming the dead job and the attempt. Any
  other lease is refused with the same "is leased by … once released"
  message as before.
- docs/design.md: "Task leases" (new paragraph) and the Dispatch policy
  list; CHANGELOG entry.

Tests:

- `crates/autobahn-server/tests/service.rs`:
  `a_claim_naming_a_failed_jobs_lease_breaks_it` (event order
  `attempt_recorded`, `lease_broken`, `task_claimed`; data names job,
  attempt, holder), `a_lease_without_a_failed_attempt_is_not_broken` (no
  attempt, another job of the same actor, a succeeded attempt, a job that
  is not the holder — all the old conflicts, no `lease_broken`),
  `two_claims_over_one_dead_lease_break_it_once` (`tokio::join!`, exactly
  one winner and one `lease_broken`),
  `a_canceled_jobs_lease_is_breakable_the_same_way` (a canceled worker's
  attempt is `failed` with error "canceled"),
  `an_expired_dead_lease_is_taken_without_a_break`.
- `crates/autobahn-client/tests/dispatch.rs`:
  `a_dispatch_breaks_the_lease_of_a_job_with_a_failed_attempt` (staged
  dead lease with a failure handoff; the dispatch succeeds at once, the
  new job's prompt carries the failure handoff, the history shows the
  break before the new claim, the job's warnings name the takeover),
  `a_dispatch_leaves_the_lease_of_a_job_without_a_failed_attempt`
  (refused exactly as today, with and without a succeeded attempt),
  `concurrent_dispatches_break_a_dead_lease_exactly_once` (two
  dispatchers on one state directory; one wins, the other gets the
  normal "already has a" refusal, one `lease_broken`).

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
- A new `lease_broken` event kind rather than a `task_released`: a
  release changes the task's state and its event is read that way
  (accounting closes lease spans on it, the supervisor's S1 classifies
  it as a taking). The break changes no state and is immediately followed
  by the new `task_claimed`, which already closes/opens those readings;
  AB-3841 made unknown kinds default to allowed in the client, and the
  break event is recorded *before* the new claim event, so no live
  supervisor reads it.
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

## Left to do

- Nothing for this task. Lead leases are untouched by design.

## How to verify

```sh
cargo test --locked -p autobahn-server --test service -- lease
cargo test --locked -p autobahn-client --test dispatch -- dead_lease failed_attempt
```
