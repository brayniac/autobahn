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
  `min_available_mib`, `max_agent_jobs`, `admission_settle_secs`,
  `lead_memory_high_mib`, `lead_memory_max_mib`, `job_memory_high_mib`,
  `job_memory_max_mib`. A zero (but `admission_settle_secs = 0`, which
  turns the settle time off), a floor at or above `MemTotal` and a max
  under its high are refused at parse
  (`host_values_that_cannot_gate_are_refused`).
- `host.rs`: `MemAvailable`/`MemTotal` from a meminfo file, the agent count
  (live lead panes on the state directory's tmux server, plus jobs past
  the queue with a live owner), the settle time from
  `locks/host-admitted`, `blocked` naming the gate and the reading, and
  the `leads check` line.
- `supervisor.rs`: a job whose spec gates goes through the queue stage
  even without `max_jobs`; the first of its worker's queue checks the gate
  under `locks/host.lock`, held until `starting`, so two queued jobs cannot
  pass one free admission. The slot-taking tail of `try_slots` became
  `leave_queue`, shared with the no-`max_jobs` path. `start_detached`
  wraps `run-job` in `systemd-run --user --scope` with
  `OOMPolicy=continue` and the job bounds, after a probe, else runs it
  bare with a warning.
- `leads/`: each launch reads the gate fresh under `locks/host.lock`
  (with the round's own sessions and launches counted) and defers a launch
  it holds, after the budget check; a client-wide notice per gate while it
  holds; `leads check` prints the reading; the AB-3891 wrapper takes the
  lead bounds as a third argument used in the probe and the exec.

Docs: README ("Headless workers", "Automatic lead sessions"),
`docs/design.md` ("The host gate", under per-worker concurrency).

## Review fixes

A T2 review rejected the first version (215cfca) on 2026-12-29. The fixes:

- A replaced binary: the job scope ran `read_link("/proc/self/exe")`,
  which reads `<path> (deleted)` after an upgrade, so every scoped start
  from a running client failed. It now runs `/proc/<pid>/exe` of the
  starting process (`scope_program`, `supervisor.rs`), and a recovery whose
  start process exits non-zero is logged. Test:
  `a_client_whose_binary_was_deleted_still_starts_scoped_jobs`
  (`tests/interrupt.rs`).
- Repeated lines: a held job logs when the gate that holds changes, not
  when the reading moves (`GateLog`), and the leads notice is one kind per
  gate with `keep_since`. Tests:
  `a_held_job_logs_once_per_gate_and_its_status_names_the_gate`,
  `the_host_notice_keeps_its_since_while_the_reading_moves`.
- A burst passed the floor: see the settle time under Decisions. Tests:
  `a_burst_at_the_floor_starts_one_job_per_settle_time`,
  `a_launch_at_the_floor_holds_the_next_for_the_settle_time`,
  `an_admission_holds_the_floor_for_the_settle_time`.
- Lead launches take `locks/host.lock` and read the gate fresh per launch
  (`Loop::host_admission`), so a dispatch cannot pass between the count
  and the launch. Test: `a_round_counts_jobs_and_waits_for_the_host_lock`.
- Leads count from live `lead-*` panes on the state directory's tmux
  server, not from records, which a stopped leads service never ends
  (`running_leads`). Test: `a_live_lead_session_counts_toward_the_agent_cap`.
- With only lead bounds set, a job gets an unbounded scope of its own, so a
  lead's jobs leave the lead's scope (`job_scope`).
- `job_status` names the gate in the queue's `held_by` (`State::host_hold`).
- A held job on an OS without MemAvailable logs that the floor does not
  gate, as the leads service does.
- A floor equal to MemTotal is refused; a cap not above `[leads]
  max_concurrent` is warned about (`HostConfig::cap_warning`).
- Tests for mutants that survived: `Config::parse` runs the `[host]` check
  (`host_values_that_cannot_gate_are_refused`), and the host lock is held
  while a job leaves the queue (`a_job_leaving_the_queue_holds_the_host_lock`,
  with a `leave_queue_pause` debug hook).

## Second review fixes

A second T2 review on 2026-12-29 confirmed the fixes above and rejected
cf22926 for two findings, with five more to fix:

- N1, a tmux that hangs froze the gate: `running_leads` ran `tmux
  list-panes` with no timeout under `locks/host.lock`, so a queued job's
  cancel took 66.8 s with a tmux that slept 60 s, and every other
  admission found the lock busy. The call is now bounded at 2 s
  (`host::LEADS_COUNT_TIMEOUT`, through `experiment::run_with_timeout`,
  which kills the call's process group) and the supervisor reads the gate
  on a blocking thread. Without `max_agent_jobs` nothing is counted and
  tmux is not run. A lead launch's tmux call, also under the lock, is
  bounded at 10 s (`tmux::LAUNCH_TIMEOUT`). A launch that timed out may
  still have started its session: the launch then kills the session by
  name (bounded too) and fails, so the record is cleared, the reservation
  released and a launch notice set, and the next round launches again. If
  the kill fails as well, the session runs with no record; the round
  counts it toward `max_concurrent` and the cap and leaves it alone, as any
  session it does not know, until the owner ends it. Tests:
  `a_tmux_that_hangs_or_fails_falls_back_to_the_lead_records`,
  `a_reading_without_the_cap_runs_no_tmux` (`host.rs`),
  `a_launch_on_a_tmux_that_hangs_times_out` (`leads/tmux.rs`),
  `a_tmux_that_hangs_does_not_hold_a_queued_cancel`
  (`tests/supervisor.rs`).
- N2, an admission time in the future held everything: after the clock
  was stepped back, `saturating_sub` read `locks/host-admitted` as "just
  admitted". A future time is now no record. Test:
  `an_admission_in_the_future_is_no_record`.
- N3: a tmux that is missing or fails while its socket exists counted 0
  leads with no word. It now counts the lead records not marked ended,
  which can count a dead session but not miss a live one the service
  launched, and a held job logs the reason once (`GateLog`), `leads check`
  on each run. (A server that is gone counts none: see the third review.)
- N4: without `[host]` a round read every job's state and `/proc/meminfo`;
  it now reads nothing and clears old host notices. Test:
  `without_host_a_round_clears_the_host_notices`.
- N5: no test failed if `host.lock` was dropped before the lead launch.
  Test: `a_launch_holds_the_host_lock_through_the_launch` (the fake mux
  tries the lock during the launch).

## Third review fixes

A third T2 review on 2026-12-30 confirmed N1 to N6 and rejected b8bf071:

- P1, a tmux server that is gone counted as one that cannot say: tmux
  leaves its socket file behind when the server exits, so `list-panes`
  failed and the fallback counted a record nobody had ended (the leads
  service off, or a reboot), which held a slot of the cap for good. After a
  failed call `running_leads` now connects to the socket; refused or absent
  means no server, so no leads and no warning. Tests:
  `a_tmux_server_that_is_gone_has_no_leads` (`host.rs`) and
  `a_live_lead_session_counts_toward_the_agent_cap`, which now leaves such
  a record behind.
- P2, `a_tmux_that_hangs_does_not_hold_a_queued_cancel` put its hanging
  tmux on the worker's PATH, not the supervisor's, so nothing hung. It now
  sets `[leads] tmux` and asserts that the count timed out.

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
- `/proc/self/exe` becomes `/proc/<pid>/exe` of the starting process
  before `systemd-run`, which execs the command and would otherwise run
  itself; a resolved path would break once the binary is replaced. The
  starting process waits for the intermediate, so the pid is alive at the
  exec.
- A burst is held by a settle time after each admission
  (`admission_settle_secs`, default 30, only with the floor set), not by a
  reservation per recent admission: a reservation needs an estimate of an
  agent's memory, which ranges from hundreds of MiB to many GiB, while the
  settle time reads the last admission's own effect. The cost is one start
  per settle time near the floor. Reopen if bursts on hosts with room to
  spare are held for long.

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

- N7 of the second review, a known limit: after a settle time ends, the
  next admission goes to whoever takes `host.lock` first. A queued job
  tries about once a second and the leads round once per round, so while
  dispatches queue near the floor they take most settle slots and lead
  launches wait. A lead deferred by a busy lock waits a whole round. Not
  fixed here: a fair order needs a shared ticket across jobs and leads,
  more than a review fix. Reopen if a lead fleet is starved behind queued
  dispatches on a host held at the floor.

- The gate is per client state directory; two clients on one host do not
  see each other's jobs.
- The settle time holds a burst even with memory to spare (see
  Decisions).
