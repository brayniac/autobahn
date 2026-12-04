---
status: open
opened: 2026-12-03
updated: 2026-12-03
task: AB-111
branch: task/ab-111
prs: [46]
---
# Four intermittent autobahn-client tests

## Goal

Four autobahn-client tests failed intermittently during AB-98's review and
AB-113's full run (AB-111; earlier notes in
`2026-12-03-busy-503.md`, "Flakes seen during review"). For each, find the
failure rate, the mechanism and a fix, and show the fix with a loop of at
least 3/p runs.

Outcome: two fixed with before and after counts; two not reproduced at
normal priority, with no mechanism found, and diagnostics added for their
next failure.

## How the runs were made

All runs were on one macOS machine (16 cores) shared with other agents'
builds, at load averages between 40 and 127. Each loop ran a copy of the
test binary built before the fix; `/tmp` scripts, not committed. A
different binary was used for "after" runs. The supervisor tests run the
`autobahn-client` binary from `env!("CARGO_BIN_EXE_autobahn-client")`, so
before and after shared one supervisor binary; none of the fixes change
it.

On this machine, 48 CPU-burning processes (3x cores) did not slow the
tests measurably: the tool-call test passed 40 of 40, with its start-up
latency (below) at most 417 ms. Running a test under `taskpolicy -c utility`
or `-c background`, which restricts it to the efficiency cores at low
priority, did slow it. Background QoS at the higher ambient loads slowed
everything far enough that 2 to 24 other tests in the supervisor binary
also failed in each run, so it is an upper bound on load, not a model of
rack-ci.

## after_a_lost_response_only_a_call_safe_to_repeat_is_sent_again

`crates/autobahn-client/tests/retry.rs`. Commit 4fa7018.

- Rate before: 27 of 200 runs alone (13.5%), 3 of 60 runs of the retry
  binary. Every failure was `retry.rs:329`, `left: "ready", right:
  "in_progress"`: the get_task after a claim whose response was lost saw
  the task unclaimed.
- Mechanism: the stub's lost-response fault ran `next.run(req).await` and
  returned a 503 in place of the response. rmcp 3.11's streamable HTTP
  server in session mode (`legacy_session_mode`, the default) queues a request into the session and returns an
  SSE stream at once, before the tool runs (`handle_post`,
  `transport/streamable_http_server/tower.rs` around line 2234,
  `create_stream`). So the 503 could reach the client before the server
  had applied the claim, and the next call read the task first. The stub
  was not modelling "applied, then lost". The client is not at fault.
- Fix: the stub reads the response body to its end before replacing it.
- After: 0 of 200 runs alone, 0 of 60 runs of the binary (3/p = 22).

## a_running_tool_call_keeps_a_quiet_worker_alive

`crates/autobahn-client/tests/dispatch.rs`. Commit 4a0f1b9. Failed twice
on rack-ci's pi target (ac9e876, `2026-12-03-busy-503.md`; PR #41) with "worker timed out: no progress for 1 s, over its
idle timeout of 1 s (idle_timeout_minutes); the last progress was started".

- Mechanism: the idle clock starts at `gate.spawned_at`
  (`crates/autobahn-client/src/supervisor.rs`, the worker stage). Before the
  first progress check can see the tool call, the supervisor writes
  `state.json` twice, reads the start time and HEAD, the gated shell execs,
  perl starts and calls `setpgrp`, and one 200 ms check interval passes. The
  test gave all of that a 1 s idle timeout. Measured with temporary
  logging in the supervisor (not committed): unloaded, the tool call was
  first seen 260-370 ms after spawn (20 runs); at utility QoS on the loaded
  machine, up to 1979 ms. A run fails when no check sees the tool call
  before spawn plus the idle timeout.
- Rate before: 0 of 40 at normal priority under 3x CPU load; 3 of 20 alone
  at background QoS; 7 of 25 at utility QoS, interleaved with the after
  runs. Every failure had the rack-ci error text. rack-ci's pi target is a
  3-CPU guest running the whole suite (`.rack-ci.toml`), so it is slower
  than this machine at normal priority.
- Fix: idle timeout 3 s, tool call 9 s (three times the idle timeout, as
  before). Production idle timeouts are in minutes, so start-up latency
  does not matter there and the supervisor is not changed.
- After: 0 of 25 at utility QoS, interleaved run for run with the 7-of-25
  before runs (3/p = 11). In 20 of those runs the latency was logged: 6
  were over 1 s, so the old test would likely have failed them, and the
  largest was 1979 ms.
- Mutation check: with `child_outside_group` returning false, the test
  fails with "no progress for 3 s".

## max_jobs_queues_a_second_job and the_queue_is_fifo

`crates/autobahn-client/tests/supervisor.rs`. Commit 23db5ac adds
diagnostics only.

- Rate: 0 of 17 full runs of the supervisor binary at normal priority (15
  plus 2), and 0 of 1 at utility QoS. At background QoS, each failed in 1
  of 5 full runs: `max_jobs_queues_a_second_job` with "started did not
  appear" (the message in `2026-12-03-busy-503.md`), and
  `the_queue_is_fifo` at its 60 s assertion. Each of those five runs also
  failed 2 to 24 other tests.
- Step times, logged temporarily: unloaded, each fifo step (a job getting
  `go` until the next job starts) took 0.6-1.6 s, and each `max_jobs`
  start up to 1.3 s. In full runs at normal priority the largest were 2.0 s
  and 1.4 s. At background QoS they spread from 1.6 s to 29 s for
  `max_jobs` (limit 30 s) and to 27.7 s and past 60 s for fifo.
- Mechanism: not found. The step times rise with load rather than
  clustering at one value, which points to the machine's slowness and away
  from a fixed stall. Three slow steps fell between 27 and 29 s, which
  could also fit a 30 s wait, such as a server call's per-try timeout
  (`try_timeout`, `crates/autobahn-client/src/tracker.rs`, at least 30 s).
  A run that logged the supervisor logs for steps slower than 8 s caught
  none.
- Change: when `wait_file` on a job file or the fifo loop times out, it
  now prints the waiting jobs' phases and the end of their supervisor
  logs. The fifo test also prints the job that last got `go`. Checked by
  setting a wait to 0 s. No time limit is changed.

## Ruled out

- 3x CPU load from busy processes as a way to reproduce on macOS: it did
  not slow the tests (40 of 40 passed, at most 417 ms latency). Reopen on a
  Linux host.
- Moving the start of the idle clock from spawn to the start of the watch
  loop: that removes only the supervisor's own writes (up to 1.2 s
  measured), not the shell and perl start-up. Production idle timeouts are
  in minutes. Reopen if a real worker is stopped at an idle timeout of
  under a minute.
- Raising the queue tests' 30 s and 60 s limits: they are 15-30 times the
  slowest step at normal priority, and only background QoS, where many
  other tests fail too, came near them. Without a mechanism, a higher limit
  would only hide the next failure. Reopen if one fails at normal priority
  or on rack-ci, using the new diagnostics.

## Left to do

- `max_jobs_queues_a_second_job` and `the_queue_is_fifo`: when either
  fails again, read the supervisor log tail the failure now prints. Check
  whether the stall is a 30 s server call or the previous job's finish.
- `a_running_tool_call_keeps_a_quiet_worker_alive`: no run on the pi
  target was made. If it fails there again, measure start-up latency on
  the pi before raising the idle timeout further.
- At background QoS, 20 of 107 dispatch tests and 2 to 24 of 71 supervisor
  tests failed in a single run. Those were not investigated.
