---
status: shipped
opened: 2026-12-29
updated: 2026-12-29
task: AB-3660
branch: task/ab-3660
prs: []
---
# A lease held by the same actor in another session is not your own

## Goal

An attended lead and an unattended lead on one machine run under the same
actor token. The server's claim check (`claim_task_with` in
`crates/autobahn-server/src/service/tasks.rs`) separates leases by actor,
and by job only when the lease's session id has a job id's form
(`Task::lease_job` in `crates/autobahn-server/src/model.rs`). So a second
session of the same actor that called `pickup` renewed the first session's
lease as its own. In the incident the task records, the unattended lead
picked up a task the attended lead was reviewing and started a duplicate
reviewer. The server has recorded `lease_session_id` since 0.1.36; this
change makes the client's `pickup` use it.

## What shipped

- `crates/autobahn-client/src/session_lease.rs`: `other_session` reads a
  `get_task` response and returns the holding session when the live lease
  is held by the caller's actor (compared by display name with `whoami`)
  in a session that is not the caller's and not a job id. It also finds the
  holder's latest progress note: the newest `progress` event by that actor
  after that session's newest `task_claimed` or `lease_renewed`.
- `Client::pickup` (`crates/autobahn-client/src/lib.rs`) runs the check
  before `claim_task`. By default it refuses, naming the session and the
  note. With `take_over` (`PickupArgs::take_over`, the MCP `pickup`'s
  `take_over: true`) it claims anyway, records a progress note naming the
  session it took the lease from (before the interrupt point, so a retry
  does not need it), and returns `taken_over_from`.
- Skills: lead-resume step 4 skips a task whose lease another session
  holds (`lease_session_id` not yours, a job id included), and the delegate
  and autobahn skills say what the refusal means and when `take_over` is
  allowed. Plugin version 0.4.22.

Tests, in `crates/autobahn-client/tests/handoff.rs`:
`pickup_refuses_a_lease_held_by_another_session_of_the_same_actor` and
`pickup_with_take_over_claims_another_sessions_lease_and_says_so`, which
both failed with the check replaced by `None`;
`a_jobs_supervisor_lease_keeps_working_beside_the_leads_session` (lead
pickup, a dispatch-style claim and renewal with the job id, the server's
job refusal while the job holds it, release to review, lead pickup again),
which failed with the job-id exemption removed. Unit tests are in
`session_lease.rs`; `tests/skill.rs`
`the_skills_tell_task_leases_apart_by_session` checks the wording.
Verification: `cargo test --locked -p autobahn-client`.

## Decisions

- In the client, not the server: the task asked for client behaviour, and
  the server already handles the job case. The check is read-then-claim,
  so two pickups racing within one round trip can both pass. Reopen (move
  the comparison into `claim_task`'s `UPDATE`) if that race is seen.
- A job id lease is left to the server: its `job_lease_conflict` refusal
  already stands, and `take_over` must not be read as overriding a job.
  Dispatch and the supervisor call `claim_task` directly
  (`crates/autobahn-client/src/dispatch.rs`, `lease.rs`), not `pickup`, so
  they are unaffected.
- A caller with no session id against a lease with one is refused: it
  cannot show it is the same session. A lease with no session id is not
  checked, since nothing tells it apart.
- Session continuity: the session id changes on /clear in Claude Code (the
  comment on `record_lead_usage_with` in `crates/autobahn-client/src/mcp.rs`,
  AB-179), so a session after /clear is refused on its own earlier lease.
  The refusal says to pass `take_over` in that case.

## Ruled out

- Comparing the latest progress note's session: progress events record no
  agent or session (`log_progress` stores only the note), so the note is
  attributed by actor and position after the holder's claim.

## Left to do

- `lead_demand` / triage reading a task's lease session for in_progress or
  review tasks, so an unattended lead does not orient onto work an attended
  session holds: not done here (the task said "consider"). The lead-resume
  wording now skips such tasks; a client-side triage filter is a follow-up.
