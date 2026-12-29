---
status: shipped
opened: 2026-12-29
updated: 2026-12-29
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
- macOS has no systemd: the probe is skipped and nothing changes.

## What shipped

- `crates/autobahn-client/src/leads/tmux.rs`: `Tmux::launch` wraps the
  command as `systemd-run --user --scope --quiet --collect
  --unit=autobahn-lead-<KEY>-<uuid>.scope --property=OOMPolicy=continue --
  <command>` (`scope_argv`, `scope_unit`) when `probe_scope` (runs `true`
  that way, once per `Tmux`) succeeds; otherwise it launches the bare
  command and logs `fallback_line` once (Linux only). It returns the unit
  the pane runs in: its own scope, or tmux's, read from the pane pid's
  cgroup (`unit_of_cgroup`). `Mux::oom_killed` reads `journalctl --user -u
  <unit>` (`oom_in_journal`). A pane ended by a signal now reads as 128
  plus the signal (`parse_pane`), where before it had no status.
- `leads/mod.rs`: `current` records `unit`; a dead pane with a nonzero
  status, or a vanished session, is checked for an OOM kill, and
  `death_reason` names it ("killed by the OOM killer, exit status 143").
  `last_end` keeps the reason; `leads list` prints it; `leads check`
  reports whether the scope launch applies.
- `docs/design.md`, "Lead sessions in tmux", states the behaviour.

Verification: `cargo test --locked -p autobahn-client` (see the commit).
`leads::tmux::tests::a_lead_scope_outlives_an_oom_kill_of_a_child` is the
acceptance run: through real tmux and `systemd-run`, with the test adding
`MemoryMax=100M` in front of the client's options, the pane's command
survives a child's OOM kill (child 137, pane status 7) and the kill is found
in the scope's journal. It skips without tmux, python3 or a user systemd.
Mutation check: with the property changed to `OOMPolicy=stop` the test
fails with `Dead(Some(143))`, the incident's status.

## Ruled out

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
  still dies, now reported as an OOM kill. `OOMScoreAdjust` on the lead's
  scope could steer the victim to the build; not tried.
