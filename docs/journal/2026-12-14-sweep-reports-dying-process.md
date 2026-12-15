---
title: The job-end sweep reported a dying process as still running
status: open
opened: 2026-12-14
updated: 2026-12-14
task: AB-198
branch: (AB-198 trial twin, worktree off main at 9504eb30, not pushed)
prs: []
---

## The problem

`a_failed_upload_is_retried_and_stored_once` fails sometimes with:

```
job 6b0dd479-140-1-0badcafe reported a problem: ... warnings: [
"processes the worker started were still running after the job-end kill:
pid 64098 .../worktree/.autobahn-worktrees/6b0dd479-140-1-0badcafe"]
```

The task description records it failing at the `job.warnings.is_empty()`
assertion in a *loaded* run, while a rerun in isolation passed, and names
the same shape in AB-140's 57 background-QoS dispatch runs (once). The
warning is the job-end sweep's `left` list: `procs::sweep_job_processes`,
at each end of a job, kills what the scan still finds to be the job's
processes and reports the rest (AB-186). The worker script here ends by
starting `git status`; the warning named a process whose working directory
was the job's worktree.

## The mechanism

`sweep_job_processes` ran its rounds like this: scan, signal every process
the scan found to be the job's, and *if the round signalled nothing, end*;
then report every process the *last scan* listed as not kept in
`SweepReport::left`. A scan is a few milliseconds of reading the process
table, and under load a killed process takes a moment to leave it. So a
round could list a process living, try to signal it, and find it already
un-signallable — its start time read as gone or zombie, because the worker's
group kill or an earlier round had already killed it and it was exiting —
and, having signalled nothing, end the sweep and report that dying process
as "still running after the job-end kill". Nothing was still running.

The same staleness bites in the other rounds too: any process that dies
between a scan and the signal makes that round signal less than the scan
promised, and the old code trusted the stale list on the way out.

## What I tried

First the reproduction, the AB-140 recipe: the test alone, every run under
`taskpolicy -c background` (macOS background QoS).

| Configuration | Runs | Failed with the sweep warning |
|---|---|---|
| Base, 16 `yes` spinners + background QoS, test alone | 6 | 0 (4 failed on "the supervisor … kept its lock": that load starves the supervisor past the test's own 10 s bound, AB-140's known ceiling, not this flake) |
| Base, 6 spinners + background QoS, test alone | 30 | 0 (no failures at all) |
| Base, 6 spinners + background QoS, whole dispatch binary | 3 | 0 (8 tests failed on other load ceilings: a job still `Running` when the test gave up, a deadline missed; none with a warning) |

Not reproduced on the base binary in 39 loaded runs, at AB-140's rate for
this warning (once in 51 whole-binary runs) a ~15% chance. What stands in
for it is deterministic and at the exact seam: the new test below fails on
the base code with precisely the shape of AB-140's occurrence and this
flake — the process in `left`, `killed` empty — and passes with the fix.

The machine could not be held still for the counts. From ~16:20 the other
AB trial twins started loading it in earnest (load average 78 → 222, other
trials' dispatch suites also queue on the shared `~/.autobahn/test.lock`),
which is why the base runs above finished at ~10 s each while later runs
took minutes to tens of minutes. Two observations from that window, both
about the ceiling, not the sweep:

| Configuration | Runs | Failed | With the sweep warning |
|---|---|---|---|
| Fixed, 6 spinners + background QoS, test alone (load rising 30→222) | 30 | 5 (3× job still `Running` at `settled()`'s 30 s bound, 2× "kept its lock" at its 10 s bound) | 0 |
| base and fixed alternating, same instant and load (~50-100), background QoS | 1 pair | base 1 ("kept its lock") | 0 |

The fixed binary's 5/30 clustered in the load spike and are the same two
asserts the base fails at under load (the AB-140 ceiling: a SIGKILLed
process under background QoS can wait minutes for CPU); the one paired
comparison that completed failed on the base and passed on the fixed
binary at load ~100. The fix adds at most one 100 ms round to a normal
sweep: the grace can only run while the scan keeps listing a process the
round could not signal, and in this test (no scope) that means a process
between "listed" and "gone", which the very next scan drops.

## The fix

A round that signals nothing no longer ends the sweep while the last scan
still lists a process that is not on the keep list. The sweep keeps
re-scanning — and re-signalling whatever it can reach — for
`procs::LEFT_GRACE` (1 s, at most 10 extra of the same 100 ms rounds)
before it reports a listed process in `left`; a round that signals
something resets the wait. A process that was sent its kill exits during
the grace and is not reported; a process really running when the grace
ends still is, with the same warning. The 50-round bound is unchanged, so
a sweep cannot outlive its old worst case by more than the grace.

Decided: make the sweep re-check, rather than let the test tolerate the
warning. The warning claims "left running", and a process that exits
moments after its kill was not; making `warnings.is_empty()` accept it
would also hide real leftovers, which is exactly what AB-186 built the
sweep to surface. The grace is a mechanism (a signalled process exits, so
only un-signallable listings can wait it out; a kept process ends the sweep
at once as before), not a widened timeout (AB-111).

## Tests

`the_job_end_sweep_waits_for_a_process_it_cannot_signal_to_exit`
(tests/supervisor.rs): a marked sleeper working outside the sweep's scope
stands for the dying process — the sweep finds it, signals nothing to it,
and can only wait and re-check. Killed 300 ms into the sweep, it must not
be reported; left running, it must be, and only after the grace has run.
With the old loop the first case fails with exactly the AB-140 shape
(the process in `left`, nothing killed); with the fix the test passes, and
the five existing `the_job_end*` tests are unchanged.

Gates on this machine while other trials loaded it: `cargo fmt --all --
--check` and `cargo clippy --workspace --all-targets -- -D warnings` clean;
REPL_WORKSPACE

## What I ruled out

- AB-129-style retry-budget starvation: different failure (that one was
  `run.attempt`), and the warnings list is what fails here.
- Widening `LEFT_GRACE` past a second: the race is between a scan and a
  signal, milliseconds; a process the sweep *can* signal that exits
  slowly is already re-signalled every round for the full 50 rounds.

## Surprises

- Under 16 spinners the test alone fails a *different* assert ("the
  supervisor started the job and then kept its lock for 10 s") — extreme
  load starves the supervisor itself, which is AB-140's known ceiling.
- This machine runs the other AB trial twins, and their dispatch suites
  queue on the same `~/.autobahn/test.lock` every autobahn test takes.
  A "single test, background QoS" run that took 10 s at 15:55 took ten
  minutes at 17:30 with no change but the neighbours. Load averages of
  78-222 are not this task's doing, and any load experiment here is
  measuring the whole flock, not one trial — worth remembering for the
  next task that wants "reproduce under load": pair base and fixed runs
  into the same instant, or wait for the twins to finish.

## What is left

- Nothing for the fix. The load reproduction of the original flake on the
  base binary did not land within the run budget (a ~2% per-run event,
  39 runs, on a machine whose load another set of trials controlled); the
  record above says so.
