---
status: shipped
opened: 2026-12-29
updated: 2026-12-31
task: AB-3891
branch: task/ab-3891
prs: []
---
# An OOM kill of one process no longer ends the lead session

## Goal

An unattended lead died at 01:55Z on 2026-12-29 and was logged as "died
(exit status 143); death 1 in a row". The user journal had, for the lead's
`tmux-spawn-*.scope`, "A process of this unit has been killed by the OOM
killer", then "Failed with result 'oom-kill'" and a 39.6G memory peak (from
the task's report, AB-3891). The same line appears for another tmux scope on
2026-12-27. One build or test that used too much memory cost the whole lead
session: its lead lease, its task leases and its unwritten handoff. Wanted:
the OOM kill fails only the killed process, and a session that does die of
one says so.

## Findings

All checked on the development machine (systemd 257.13, tmux 3.5a, cgroup
v2), 2026-12-29.

- `systemctl --user show -p DefaultOOMPolicy` is `stop`, and a
  `tmux-spawn-*.scope` has `OOMPolicy=stop`. tmux (built with systemd
  support) puts each pane in such a scope. When the kernel kills a process
  in it, systemd stops the scope: SIGTERM to everything in it, hence 143.
- Reproduced with `systemd-run --user --scope -p MemoryMax=100M
  -p MemorySwapMax=0` around a shell that starts a 300 MB allocation
  (python3 `bytearray`). Default policy: the scope's run exits 143, and
  through tmux the pane is dead with signal 15. With
  `-p OOMPolicy=continue`: the child dies with 137, the parent goes on and
  exits with its own status, and the journal still logs "A process of this
  unit has been killed by the OOM killer" (without "Failed with result").
- Job supervisors and their workers run in the lead's scope. This entry was
  written by a worker whose `/proc/<pid>/cgroup` is the dispatching lead's
  `tmux-spawn-*.scope`, as are its supervisor (`run-job`), the lead's
  `claude`, its `autobahn-client` MCP process and other workers' `cargo
  test` runs. So a worker's build that runs out of memory stopped the lead
  and every job it had in flight. With the lead's command in a scope of its
  own with `continue`, they inherit that scope and the same protection.
- Jobs started by the `autobahn-client service` unit (resume) run in that
  unit's cgroup, which has `OOMPolicy=stop` and `KillMode=process`
  (`crates/autobahn-client/src/service.rs`, `systemd_unit`). Inferred, not
  tested: an OOM kill there stops the service's main process only, and
  `Restart=on-failure` restarts it; its jobs live on. Not changed here.
- tmux 3.5a asks systemd for the pane's `tmux-spawn-*` scope after the
  fork and does not wait for it (the review of the first attempt, cc64ee0,
  from tmux's `spawn.c` and `compat/systemd.c`). A `systemd-run --scope` run at
  once by the pane can start its scope first; tmux's scope then takes the
  pid back and the lead runs under `OOMPolicy=stop`. The review measured it
  in 6 of 350 launches, and the first attempt's acceptance test failed 8 of
  350 runs. A wrapper that waits until its cgroup is no longer the tmux
  server's, then starts the scope, was in the client's scope in 150 of 150
  launches (the review's run).
- The first attempt probed `systemd-run` once in the service's environment,
  but the pane runs in the tmux server's. With `XDG_RUNTIME_DIR` and
  `DBUS_SESSION_BUS_ADDRESS` both missing from the server's environment,
  every lead died at once with status 1 (the review's finding). The probe
  now runs in the pane.
- tmux gives a dead pane either `#{pane_dead_status}` or
  `#{pane_dead_signal}`. Folding the signal into a status (128 + n), as the
  first attempt did, turned a lead that suspended properly and was then
  killed into a death with back-off (the review's finding). The signal is
  now kept apart and used only in the death's reason.
- Right after `new-session` returns, the pane's pid can still be tmux's
  fork, before its exec of the wrapper: its cmdline is the server's, and
  its cgroup the server's or tmux's scope. The first version of
  `settled_unit` (d5ebd4a) took such a pid as settled and reported
  `tmux-spawn-*` or no unit for a pane that then reached the client's
  scope: `every_launch_ends_in_the_clients_scope` failed in 7 of 16 runs of
  `leads::tmux::tests` with 4 test threads. An instrumented copy of the
  wrapper had 40 of 40 launches in their own scope, waiting at most one
  20 ms step. A pid whose cmdline is the server's now counts as starting.
- With that fixed, `every_launch_ends_in_the_clients_scope` still failed in
  3 of about 50 runs (129c3f4): a pane alive, with no fallback line (so the
  probe had succeeded), read as in its `tmux-spawn-*` scope. I first took
  it for tmux's scope coming after the 2 s wait and taking the pid back,
  and made the wait longer (99d4200). That was wrong: the wrapper had
  waited only 2 or 6 steps of 20 ms, so tmux's scope had come in time, and
  with the pid's cmdline and its cgroup re-read a second later in the
  test's message, the next failure showed the pid already running the
  command (`sh -c "sleep 30"`) and, a second later, in the client's scope.
  `systemd-run --scope` can exec the command a moment before the pid shows
  in the scope's cgroup. The wrapper now exports `AUTOBAHN_LEAD_SCOPE=<unit>`
  on that path, and `settled_unit` keeps reading the cgroup while the pid's
  environment has it. The longer wait was kept, at 10 s rather than 30 s,
  only where tmux will ask for a scope (its server has libsystemd mapped
  and a user bus in its environment); no measurement shows tmux's scope
  later than 2 s. In 200 concurrent launches of the instrumented wrapper
  70 waited the full 2 s, but in those no tmux scope came at all, and none
  was taken back.
- After that fix (ca78ecc), 2 runs in 118 still failed the same test, each
  `settled_unit` having stopped on a cmdline that its debug line showed as
  the wrapper's (`sh -c n=0 m=100 ...`), which `still_starting` should have
  read as starting through `args[3] == "autobahn-lead-scope"`.
  `settled_unit` now reads the cgroup for 2 s more before it reports a
  unit other than the client's scope, and its debug line gives the
  cmdline's length, argument count and `args[3]` (f587c07). The next odd
  settle, 110 µs after `new-session`, read 32 bytes in 3 arguments, `sh -c
  n=0 m=100...`: a read of `/proc/<pid>/cmdline` during the exec of `sh`
  can return only the start of the cmdline. The 2 s reread covered it (the
  run passed). `still_starting` now also counts a `sh -c` whose script is
  a prefix of the wrapper's. `settled_unit` and `AUTOBAHN_LEAD_SCOPE` were
  then removed (see Ruled out): a round reads the unit once, at least a
  round after the launch, and a read that comes in the moment between
  `systemd-run`'s exec and the cgroup move is corrected by the next round;
  only its fallback line would be wrong. Reopen if a fallback line is
  logged for a session whose `current.unit` later reads as its own scope.
- tmux can report a pane dead before it has reaped the command, with
  neither `#{pane_dead_status}` nor `#{pane_dead_signal}`: the acceptance
  test once read `Dead { status: None, signal: None }` for a pane whose
  screen already showed the child's 137. The test now waits for the status.
  The leads loop reads such a pane as main did, as exit 0; not changed
  here. Reopen if a death is seen classified clean with an exit status in
  its saved log.
- In a scope with `continue` the journal logs only "A process of this unit
  has been killed by the OOM killer", for any victim; "Failed with result
  'oom-kill'" appears only where systemd stopped the scope. So the first
  line alone does not say the lead died of it (the review's finding).
- macOS has no systemd: the pane runs the bare command, as on main.

## What shipped

- `crates/autobahn-client/src/leads/tmux.rs`: on Linux `Tmux::launch` runs
  `wrapper_argv`: `sh -c WRAPPER autobahn-lead-scope <systemd-run> <unit>
  <command>`, and returns once tmux has started the pane. `WRAPPER` waits,
  by `date +%s`, at most 10 s where tmux will ask for a scope (see
  Findings), else 2 s, while `/proc/self/cgroup` equals `/proc/$PPID/cgroup`
  (the tmux server's). It then runs `systemd-run --user --scope ...
  --property=OOMPolicy=continue <x> -- true` (under `timeout 10` where it
  exists) with `<x>` first `--expand-environment=no`, then `--quiet` for a
  `systemd-run` that refuses that option, and on the first success execs
  the command through `systemd-run --user --scope --quiet --collect
  --unit=<unit> --property=OOMPolicy=continue <x>`; otherwise it prints why
  to the pane and execs the bare command. A Linux without systemd starts
  the lead after the 2 s wait, with that one line in the pane.
  `Mux::pane_unit` reads the pane pid's cgroup once: `Starting` while the
  pid is tmux's fork, the wrapper or `systemd-run` (`still_starting`, which
  also counts a partial read of the wrapper's cmdline), `Settled(None)` for
  the tmux server's cgroup, else `Settled(<unit>)`. `Pane::Dead` carries
  `status` and `signal`. `Mux::oom` runs `journalctl --user
  --since=@<start> -u <unit>...` through `tokio::process` with a 10 s
  timeout, so it does not block the service, into `Oom::Killed` or
  `Oom::Stopped` (`oom_in_journal`).
- `leads/mod.rs`: each round, while a live session's `current.unit` is not
  its own scope, `read_unit` reads `pane_unit` once and stores a settled
  unit; the first time a session is seen settled in another unit the round
  logs `fallback_line`. At a session's end (not one the client killed) the
  journal is read for `scope_unit(key, session)`, whose name is always
  known and holds the session's uuid, so it cannot match an earlier
  session, and for `current.unit` if it is another; `--since` the
  session's start keeps a `tmux-spawn-*` name's earlier runs out. `Ended`
  records `signal` and `oom`. Clean or died is decided from the status as
  on main. `death_reason` names an OOM death for `Oom::Stopped`, or for
  `Oom::Killed` with SIGKILL (signal 9 or status 137); for any other end
  with an OOM kill in the journal it adds "(an earlier OOM kill in its
  scope)". `last_end` keeps the reason; `leads list` prints it; `leads
  check` says what a launch does and whether `systemd-run` works from its
  own environment.
- `docs/design.md`, "Lead sessions in tmux", states the behaviour.

A lead that runs in tmux's own scope (the fallback) and dies before any
round has read its unit gets no OOM reason: only its own scope's journal is
read, and the pid is gone. Reopen if such a death is seen; the launch could
then read the unit once a few seconds after `new-session`.

Verification, on the development machine: `XDG_RUNTIME_DIR=/run/user/$UID
cargo test --locked -p autobahn-client`. In `leads::tmux::tests`:
`a_lead_scope_outlives_an_oom_kill_of_a_child` is the acceptance run:
through real tmux and `systemd-run`, with the test adding `MemoryMax=200M
MemorySwapMax=0` in front of the client's options, a child that sets its
`oom_score_adj` to 1000 and asks for 400 MB is killed (137), the pane's
command goes on to exit 7, and the scope's journal has `Oom::Killed`. The
child runs only if its cgroup is the capped scope, so a launch that missed
the scope fails the test instead of allocating outside the cap. Mutation
check: with the wrapper's policy changed to `stop` it fails with `Dead {
status: None, signal: Some(15) }`, the incident.
`every_launch_ends_in_the_clients_scope` launches 40 panes, waits for each
to settle through `pane_unit`, and checks each pid's cgroup half a second
later. `a_tmux_server_without_a_user_bus_runs_the_bare_command` starts the
tmux server without `XDG_RUNTIME_DIR` and `DBUS_SESSION_BUS_ADDRESS`; the
command runs bare and exits 7.
`without_systemd_or_the_property_the_launch_runs_the_bare_command` uses a
missing `systemd-run` and one that refuses the property, and
`a_systemd_run_without_expand_environment_still_gives_the_scope` one that
refuses `--expand-environment=no` (it fails with the `--quiet` form taken
out of the wrapper). At 89ff174, `leads::tmux` passed 30 of 30 runs in a
row (`AUTOBAHN_TEST_SYSTEMD=1`, `--test-threads=4`; the variable did not
reach the test binary then, see below, so this run does not show that no
test skipped). In `leads::tests`,
`a_lead_in_tmuxs_own_scope_is_logged_once_and_its_oom_stop_found` checks
the fallback line (once over several rounds, none while starting) and the
journal read of both units, and
`a_lead_that_dies_before_its_unit_is_read_has_its_own_scope_read` the
death before the first read. The `leads::tmux` tests skip, printing why,
where tmux, a user systemd or python3 is missing (the `leads::tests` ones
use a fake tmux and do not skip); with `AUTOBAHN_TEST_SYSTEMD=1` a skip
fails (only since AB-5451; before it the scrub removed the variable, see
"Follow-up (AB-4114)"). No CI configuration in this repository sets it, and
whether rack-ci's hosts have tmux and a user systemd was not checked, so CI
may skip them.

## Ruled out

- Trusting the unit the launch asked for: tmux can take the pid back after
  `systemd-run`'s scope has started (Findings). Reopen if tmux waits for its
  scope job before running the pane's command.
- Probing `systemd-run` once in the service and caching it: the service's
  environment is not the pane's (Findings), and a cached failure outlives
  its cause.
- Waiting in the launch for the pane to reach its unit (`settled_unit`,
  d5ebd4a to 9fe810e): it was the largest part of the change, blocked the
  leads loop with `std::thread::sleep` for up to 25 s per launch, read the
  lead's environment (`AUTOBAHN_LEAD_SCOPE`), and still recorded the wrong
  unit when a launch was slower than its limit; under load the wrapper
  needs longer than any wait the loop can afford. The per-round read
  replaces it. Reopen if a round's single read is seen to record a wrong
  unit that the next round does not correct.
- Counting the wrapper's waits in 20 ms steps: at a load of 180 the 10 s
  wait took 24.7 s (the second review). It uses the clock.
- Choosing `--expand-environment=no` from `systemd-run --version`
  (`extra_option`): the wrapper tries both forms instead, with one call
  fewer at launch; the second review ran 100 launches, 25 of them with a
  `systemd-run` that refuses the option, all in their own scope.
- `systemctl --user set-property --runtime <scope> OOMPolicy=continue` on
  the running `tmux-spawn-*.scope`: refused, "Cannot set property
  OOMPolicy, or unknown property" (systemd 257). Reopen if a systemd
  version accepts it at runtime; it would keep the pane in tmux's scope.
- Changing the user manager's `DefaultOOMPolicy` or the tmux server's
  configuration: the task forbids changing the owner's configuration, and
  it would affect every unit.
- A `MemoryMax` on the lead's scope with the client choosing the number:
  see the open option below; no value is known to be right.

## Open options (not built)

- Limit concurrent builds: the machine has 125 GB and no swap and runs
  several leads and workers, each free to run `cargo` with all cores. A
  client-wide cap on concurrent `cargo build`/`test` (for example a jobserver
  or `CARGO_BUILD_JOBS` per job derived from free memory) would make an OOM
  kill rarer, where this change only makes it cheaper. It needs a measure
  of peak memory per job first.
- A `MemoryMax` (or `MemoryHigh`) per lead scope, a `[leads]` setting
  passed as another `--property`: it would confine an OOM kill to the
  session that caused it, rather than the kernel picking the largest
  process on the machine, which may be another lead's. With
  `OOMPolicy=continue` the cost is one failed command. Open: the value,
  and that the lead's jobs share its scope, so the limit would cover them
  too.
- The service unit's `OOMPolicy` (see Findings): reopen if a resumed job's
  OOM kill is seen to restart the service.
- The kernel can choose the lead CLI itself as the victim. Then the session
  still dies, now reported as "killed by the OOM killer". `OOMScoreAdjust`
  on the lead's scope could steer the victim to the build; not tried.

## Follow-up (AB-4114)

Review remarks from AB-3891 addressed on `task/ab-4114`:

- **Save death before journal read:** `leads/mod.rs` now persists `Ended`
  with `oom: None` for both `Pane::Missing` and `Pane::Dead` before
  awaiting `self.oom`, then writes again if an OOM reason is found. A
  service that starts with a saved end that has no OOM reason, and that the
  client did not kill, reads the journal again, so a stop during the read
  loses neither the status nor the reason. Tests:
  `a_dead_pane_is_saved_before_the_oom_journal_read_returns` and
  `a_stop_during_the_journal_read_*`.
- **Empty `systemd-run` timeout reason:** `WRAPPER` in `leads/tmux.rs`
  says "systemd-run gave no answer within 10 s" when `timeout` ended the
  last try (status 124), and names the status when `systemd-run` failed
  without a message (`the_wrapper_says_why_systemd_run_gave_no_scope`).
- **Fallback log line wording:** `fallback_line` now covers both a lead
  started by a client without the wrapper and a `systemd-run` failure whose
  reason is in the pane.
- **Design doc:** `docs/design.md` now notes that the fallback line is
  logged once for each session, and again by a restarted service, and that
  a lead in tmux's own scope dying before its unit is first read gets no OOM
  reason.
- **Memory test guard:** `a_lead_scope_outlives_an_oom_kill_of_a_child`
  checks that the scope's `memory.max` reads `209715200` before allocating
  400 MB, skipping otherwise.
- **Found, not fixed here:** the test harness removes every `AUTOBAHN_*`
  variable before a test starts (`test-support/hygiene.rs`), so
  `AUTOBAHN_TEST_SYSTEMD=1` does not make a skip fail, unlike what
  "Verification" says above. Run with `--nocapture` and look for
  `skipped:`. Fixed by AB-5451 (2027-01-01,
  `2027-01-01-skip-variables-kept.md`): the scrub keeps the variable, and a
  skip prints `test skipped: <test>: <reason>` without `--nocapture`.
