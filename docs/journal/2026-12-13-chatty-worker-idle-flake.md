---
status: shipped
opened: 2026-12-13
updated: 2026-12-13
task: AB-140
branch: task/ab-140
prs: [142, 145]
---
# a_worker_that_keeps_printing_runs_past_its_idle_timeout fails under load

## Goal

The test (`crates/autobahn-client/tests/dispatch.rs`) failed once on
2026-12-07 in a full workspace run at 438a96b, while other workers were
building on the machine. Reproduce it and decide whether its 1.5 s idle
timeout is too tight or the supervisor misses output under load. Earlier
load-only flakes: `2026-12-03-flaky-client-tests.md`.

Outcome: not reproduced at normal or utility priority. It does fail at macOS
background QoS, where the processes are starved of CPU. The AB-140 review
reproduced a second cause: with the idle timeout (1.5 s here) under
`CHECK_TIMEOUT` (10 s), a baseline progress check that times out leaves no
baseline, and the next check reports no progress, so a printing worker is
stopped as idle. AB-194 fixed that. The captured runs cannot say whether it
caused any of the background-QoS failures. The test's timing is unchanged.
The report shows the stop reason, the state and the log tails, and since
AB-194 `supervisor.log` records a timed-out progress check.

## The original failure

At 438a96b, `dispatch.rs:3250` is
`assert_eq!(job.state, JobState::Succeeded, "{:?}", job.error)`. By then the
test had seen output move the deadline more than 2 s. The assertion message
was not kept. It printed only `job.error`, which is `None` for a job that is
still running after `d.wait`'s 60 s, and the stop reason for a failed one.

## Runs

One 16-core macOS machine shared with other agents' builds. "Loaded" is the
ambient load plus this task's own loops; 1-minute load averages ran from about
60 to 250, apart from the stall listed under "Not explained".

| How | Runs | Failures of this test |
| --- | --- | --- |
| Test alone, normal priority | 86 | 0 |
| Whole `dispatch` binary, up to three at once | 51 | 0 |
| `cargo test --workspace --all-targets --locked` | 4 | 0 |
| Test alone, `taskpolicy -c utility` | 33 | 0 |
| Test alone, `taskpolicy -c background` | 57 | 14 |

## Background QoS failures

These are an upper bound on load, not a model of a normal run (AB-111 found
the same).

- Idle stop at start (captured): `worker timed out: no progress for 47 s,
  over its idle timeout of 1 s (idle_timeout_minutes); the last progress was
  started`. The log held only `tick 0` at the stop, so the worker had printed
  at most one line in 47 s.
- Idle stop mid-run (inferred): the log ended at `tick 6`, and `deadline_ms`,
  which is the time of the write once the timer has passed, was 31.5 s after
  `last_progress_ms`. The report used for that run did not print the stop
  reason.
- `d.wait`'s 60 s ran out while the supervisor was still finishing a job whose
  worker had exited normally, or with the phase still `running`.
- The second `running_state_where` found the job already `finishing` (5 runs,
  end reason not recorded), or its 20 s ran out (1 run).

In one run a `git rev-parse` child of the test process had been runnable for
4.5 minutes with 0:00.00 CPU time, which shows how starved those processes
were.

## Decisions

- No change to the 1.5 s idle timeout or the 20 s and 60 s limits. At normal
  priority the worker's loop, polled every 50 ms, had a longest gap between
  lines of 0.359 s over 81 runs at load 70-95, against the 1.5 s timeout.
  Without a reproduction, a higher limit would only hide the next failure.
  Open a new entry linking this one if the test fails at normal priority
  or in CI. The new report shows the stop reason, and `supervisor.log`
  shows a timed-out progress check.
- The failure report (`job_report` in `dispatch.rs`) prints the job, all of
  `state.json` and the ends of the supervisor and worker logs, and
  `running_state_where` prints the state when the job has left `running`.

## Checked

Mutations, each failing the test:

- The worker sleeps 4 s before one tick: `TimedOut`, "no progress for 1 s ...
  the last progress was output", visible in the new report.
- `Probe::check_inner` (now `Probe::check`, `src/progress.rs`) ignores the
  log's size: the job is stopped, and the test fails with "the job left
  running first".

## A slow progress check discarded output progress (fixed, AB-194)

`Probe::check_inner` (`src/progress.rs`) awaited `git rev-parse --verify
HEAD` (on the first call, also `Repo::open`'s `rev-parse --show-toplevel`)
before it read the log's size, and `CHECK_TIMEOUT` (10 s) covered both. A
check that timed out returned `None` and logged nothing. Two mechanisms
followed:

- At the deadline the supervisor runs one final check. If it timed out, the
  worker was stopped as idle while it was printing.
- If the first (baseline) check timed out, `last` stayed `None`, and the next
  completed check reported no progress. The AB-140 review reproduced this with
  an 11 s delay injected into the first `head()` call and a worker printing
  every 300 ms: "no progress for 10 s ... the last progress was started".

`Probe::check` now reads the files first and gives `head()` its own timeout,
keeping the last `HEAD` when it expires, and logs either timeout to
`supervisor.log`. `a_printing_worker_is_not_stopped_when_git_is_slow`
(`tests/dispatch.rs`) delays every `head()` past a 2 s git timeout, with a
1.5 s idle timeout. With the previous `check` and the same two test hooks
ported onto it, the job ended `TimedOut`, "the last progress was started".

Whether this explains the background-QoS failures above is not known. It
matches the one captured stop "at start" in kind, but that log held only
`tick 0` after 47 s, so that worker was starved as well, and no captured run
could show whether a check had timed out. The mid-run stop and the `d.wait`
and `running_state_where` failures were not re-run at background QoS. The
entry is closed because the known defect is fixed. Open a new entry linking
this one if the test fails at normal priority or in CI, or if a failure's
`supervisor.log` shows a timed-out check.

## Not explained

- A stall: from about 08:14 to 08:24 PST on 2026-12-13 two `dispatch` binary
  runs and a workspace run stopped making progress together, and the 1-minute
  load fell to 2. `pmset -g log` showed no sleep. In the same window
  `extend_job_moves_the_deadline_up_to_the_cap` failed in both `dispatch` runs
  and 10 tests in `tests/supervisor.rs` timed out.
- A first gap measurement, which read the loop's output through a pipe, saw
  one 38 s gap at normal priority in 18 runs. It could not tell the writer
  stalling from the reader stalling. The 81 runs above, which time both, saw
  none.

## Other test failures seen

- `a_failed_upload_is_retried_and_stored_once`, once: warning "processes the
  worker started were still running after the job-end kill: pid 16942 in
  .../worktree". This is a different failure from AB-129's; not investigated.
