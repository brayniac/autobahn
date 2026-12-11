---
status: shipped
opened: 2026-12-11
updated: 2026-12-11
task: AB-104
branch: task/ab-104
prs: []
---

# Stop a worker's tool calls in other process groups when its job stops

## Goal

`dispatch::kill_group` and `term_then_kill` (added in AB-65,
[2026-12-03-worker-deadlines.md](2026-12-03-worker-deadlines.md)) signalled
only the worker's process group. Claude Code runs each Bash tool call in a
group of its own and pi 1.5.0 spawns its bash tool detached
(docs/design.md, "Worker deadlines"), so a tool call running at a stop
(deadline, cap, `cancel_job`, a signal to the supervisor) was not signalled
and could keep running after the job ended.

## What shipped

- `crates/autobahn-client/src/procs.rs`: `outside_groups(pgid)` follows
  parent pids down from every member of `pgid` and returns an
  `OutsideGroups`: the groups of the descendants found and every live member
  of those groups, each with its start time (`procs::start_time`).
  `OutsideGroups::signal` sends a signal to each group that still has a
  member with a recorded pid and the same start time. Groups 0 and 1, the caller's group and the
  groups of the caller's ancestors are never returned.
- `crates/autobahn-client/src/supervisor.rs`, `term_then_kill`: reads the
  groups before the SIGTERM and sends them SIGTERM with the worker's group;
  reads again on each 1 s poll of the grace period and sends any new group
  SIGTERM; passes them to `dispatch::kill_group_with` for the SIGKILL.
- `crates/autobahn-client/src/dispatch.rs`: `kill_group` reads the groups
  before the SIGKILL of the worker's group, if the worker is unreaped or its
  group has a live member, and kills them too;
  `kill_group_with` also kills groups found earlier.
- Tests: `outside_groups_follows_descendants_and_skips_the_callers_groups`,
  `outside_groups_never_returns_the_callers_or_its_ancestors_groups` and
  `outside_groups_matches_a_member_by_pid_and_start_time` (unit, procs.rs); in `tests/dispatch.rs`,
  `a_tool_call_in_its_own_group_is_stopped_at_the_deadline` (the tool call
  gets SIGTERM at the cap and is gone),
  `a_tool_call_that_ignores_sigterm_is_killed_after_the_grace` and
  `a_tool_call_in_its_own_group_is_killed_by_cancel`. The tool call is a
  `perl -e 'setpgrp(0, 0); ...'` child of the worker script, as in
  `a_running_tool_call_keeps_a_quiet_worker_alive`.

## Decisions

- The groups are recorded at the SIGTERM, before the worker exits. A test
  showed why: with the read before the SIGTERM removed (mutation 3 below),
  the worker exits on SIGTERM, its tool call is reparented, the read at the
  SIGKILL finds nothing, and the tool call survives.
- The grace period ends when the worker's group is empty, as in AB-65,
  without waiting for the tool calls' groups. They got SIGTERM at the same
  moment as the worker; waiting for them would keep a job whose worker has
  exited open for up to 60 s on a tool call that ignores SIGTERM, and
  `error` ("it exited after SIGTERM") describes the worker.
- A group is signalled at the SIGKILL only while it has a member with a
  recorded pid and the same start time as recorded. A group whose members
  all exited frees its id; a new process could get that pid and lead a new
  group with that id within the grace period. A check on the pid alone
  would pass for it, since the recorded pids include the old leader's,
  which equals the group id. The start time is read again just before
  `killpg`; a reuse between that read and the signal is not guarded.
- No walk once the worker is reaped and its group is empty
  (`term_then_kill`'s poll, `kill_group_with`). The group id can then be
  reused, and the walk would take the new group's members for the
  worker's. The groups recorded earlier are still signalled. While the
  worker is unreaped its pid, and so the group id, cannot be reused; after
  it is reaped, the id stays the worker's while the group has a member,
  so a group that empties and is reused between two checks is not
  guarded.
- The supervisor's group and its ancestors' groups are excluded. The
  supervisor forks and calls `setsid` (supervisor.rs), so no
  descendant of the worker can join the lead's group; the exclusion is a
  second guard and costs one walk up the parent chain.
- Kept: a live child of the worker in another group counts as progress for
  as long as it runs (design.md, "Worker deadlines").

## Ruled out

- Stop counting a live out-of-group child as progress after the idle
  timeout when it has no CPU time and no output. It would also stop
  counting a wait the worker prompt asks for (a tool call waiting on a
  remote run, `gh run watch`, a `sleep` loop), which uses next to no CPU,
  and `max_minutes` bounds the cost. Reopen if dispatched jobs are seen
  running to their cap on a leftover background process.

## Claude Code and SIGTERM

The AB-65 question: does Claude Code end its running tool calls on SIGTERM?
Yes, for 2.1.345. Run by hand on macOS on 2026-12-11, not through dispatch:
`claude -p --model haiku --allowedTools Bash` ran a foreground `perl`
command that wrote its pid and installed a SIGTERM handler writing a marker
file. `ps` showed the command in a group of its own (pgid = its pid), with
its parent shell in another group. `kill -TERM` to the `claude` pid: 5 s
later the marker file existed and neither process was alive. So for a
Claude Code worker the new signal is a second SIGTERM, and the change
matters for a tool call that ignores SIGTERM, for pi, and for a stop by
SIGKILL (`cancel_job`, a signal to the supervisor), where Claude Code gets
no chance to forward anything.

## Verification

- `cargo test -p autobahn-client --test dispatch tool_call` (four tests,
  including AB-65's) and `cargo test -p autobahn-client --lib
  outside_groups`: pass on macOS.
- Mutations, each run against the three new dispatch tests:
  1. `outside_groups` returns no groups: all three fail ("survived").
  2. No SIGTERM to the groups at the start of the grace period: the
     deadline test fails ("the tool call did not get SIGTERM").
  3. No read of the groups before the SIGTERM: the deadline test and the
     ignores-SIGTERM test fail ("survived the deadline"); cancel passes, as
     expected, since `kill_group` reads them before its SIGKILL.
  4. No read of the groups in `kill_group_with`: the cancel test fails
     ("survived cancel_job"); the other two pass, since `term_then_kill`
     read the groups before the SIGTERM.
- Start-time mutation: `OutsideGroups::has_recorded_member` matching on
  the pid alone (start-time comparison dropped) fails
  `outside_groups_matches_a_member_by_pid_and_start_time` at the assertion
  for a member with a recorded pid and a different start time.
- Re-checked by a second worker on the same day: mutations 1-3 re-run with
  the results above, mutation 4 added, and the four tool-call tests run
  with `sh` resolving to `/bin/dash` (a `sh -> /bin/dash` symlink first in
  `PATH`, which dispatch passes to the worker): pass. Not run on Linux
  locally; the pi rack-ci target is the first Linux run.
- The Claude Code check above was repeated by the second worker with the
  same result (tool call pgid = its pid, marker written, both gone 5 s
  after SIGTERM to `claude`). From inside a dispatched Claude Code worker,
  `ps` showed its Bash tool shell in a group of its own, a child of
  `claude`, which leads the worker's group, under a supervisor whose
  parent is pid 1.

## Left to do

- Codex: where its tool calls run is not checked.
- Recovery after a lost supervisor (`recover_main`) still kills only members
  of the worker's group with `AUTOBAHN_WORKER=<id>` in their environment.
  Tool calls inherit that variable, so recovery could find them by
  environment across all processes; not done.
- A descendant that left the worker's tree before the stop (forked twice) is
  not found.
