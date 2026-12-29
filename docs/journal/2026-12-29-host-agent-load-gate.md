---
status: shipped
opened: 2026-12-29
updated: 2026-12-29
task: AB-4231
branch: task/ab-4231
prs: []
---
# Gate agent load against the host's memory, and bound lead and job scopes

## Goal

A host shared by VMs, builds, services and agents had no limit on agent
load: a burst of attended dispatches on top of a lead fleet squeezed one
host to about 2 GiB available, and a calm moment with a dozen lead
sessions up left about 15 GiB of the memory not carved out for VM
hugepages. `max_jobs` bounds one worker only, and the AB-3891 entry
(`2026-12-29-lead-oom-scope.md`) left a per-session `MemoryMax` open. Moving
workers to other hosts does not help: subscription workers run where the
logins are (AB-4231).

## What shipped

`crates/autobahn-client`:

- `config.rs`: the optional `[host]` table (`HostConfig`):
  `min_available_mib`, `max_agent_jobs`, `lead_memory_high_mib`,
  `lead_memory_max_mib`, `job_memory_high_mib`, `job_memory_max_mib`.
  Zero, a floor above `MemTotal` and a max under its high are refused at
  parse (`host_values_that_cannot_gate_are_refused`).
- `host.rs`: `MemAvailable`/`MemTotal` from a meminfo file, the agent count
  (lead sessions on record not ended, plus jobs past the queue with a live
  owner), `blocked` naming the gate and the reading, and the `leads check`
  line.
- `supervisor.rs`: a job whose spec gates goes through the queue stage
  even without `max_jobs`; the first of its worker's queue checks the gate
  under `locks/host.lock`, held until `starting`, so two queued jobs cannot
  pass one free admission. The slot-taking tail of `try_slots` became
  `leave_queue`, shared with the no-`max_jobs` path. `start_detached`
  wraps `run-job` in `systemd-run --user --scope` with
  `OOMPolicy=continue` and the job bounds, after a probe, else runs it
  bare with a warning.
- `leads/`: the round computes the gate once (with its own sessions and
  launches counted) and defers a launch it holds, after the budget check;
  a client-wide `host` notice while it holds; `leads check` prints the
  reading; the AB-3891 wrapper takes the lead bounds as a third argument
  used in the probe and the exec.

Docs: README ("Headless workers", "Automatic lead sessions"),
`docs/design.md` ("The host gate", under per-worker concurrency).

## Decisions

- Opt-in, no default floor: a default would queue dispatches on small
  hosts with no word from the owner, and make the test suites depend on
  the memory of the machine running them. README gives example values.
  Reopen if owners ask for a safe default once the gate has run a while.
- Gate in the supervisor's queue stage, not in `dispatch` before the
  claim: the task asked for the existing queue path, and a held job keeps
  the claim, the lease renewals and the cancel path of a `max_jobs` job.
- No `MemAvailable` (macOS): the floor fails open and the leads service
  logs it once; failing closed would stop every launch for good.
- Job scope unit names carry a nanosecond suffix: a recovery may start
  while the dead job's worker still holds the old scope's name.
- `/proc/self/exe` is resolved before `systemd-run`, which execs the
  command and would otherwise run itself.

## Ruled out

- Gating in `dispatch` before the claim (see Decisions). Reopen if a
  queued job's held lease turns out to block other clients' work.

## Verification

`cargo test --locked -p autobahn-client`: the new tests are
`the_host_floor_queues_a_dispatch_until_memory_frees`,
`the_agent_cap_queues_a_dispatch_across_workers` and
`job_scopes_carry_the_host_memory_bounds` (`tests/supervisor.rs`, a fake
meminfo and a fake `systemd-run` that records its arguments),
`the_host_floor_defers_a_launch_until_memory_frees`,
`the_agent_cap_defers_a_second_lead` and
`leads_check_prints_the_host_gate_and_reading` (`leads/tests.rs`),
`the_host_gate_defers_a_launch` (`leads/decide.rs`),
`the_wrapper_runs_the_command_in_a_scope_with_oom_policy_continue`'s
props assertions
(`leads/tmux.rs`) and the `host.rs` unit tests.

## Left open

- The gate is per client state directory; two clients on one host do not
  see each other's jobs.
- A dispatch's gate counts lead sessions from the state directory's lead
  records; a foreign tmux session the leads loop sees (and counts for its
  own launches) is invisible to it.
