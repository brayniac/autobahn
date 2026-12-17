---
status: shipped
opened: 2026-12-16
updated: 2026-12-16
task: AB-1235
branch: task/ab-1235
prs: []
commits: [4c38f546]
---
# `a_printing_worker_is_not_stopped_when_git_is_slow`: supervisor timed out an already-exited worker while `HEAD` checks overran

## Goal

`a_printing_worker_is_not_stopped_when_git_is_slow`
(`crates/autobahn-client/tests/dispatch.rs`) failed on `rack-ci/test` (pi
target, 3-CPU Debian 13 guest) on PR #203 (`Version 0.1.29`, head `e2c72d37`,
experiment `01a28294-8d01-71fa-3d3d-6c49e3d7465d`), which changed only
`Cargo.toml`, `Cargo.lock` and `CHANGELOG.md`. `worker.log` had all 15 lines
(`tick 0` through `tick 14`), yet the supervisor reported:

```
worker timed out: no progress for 6 s, over its idle timeout of 1 s (idle_timeout_minutes); the last progress was output; it exited after SIGTERM
```

with `duration_ms: 14757`, `last_progress_ms: 1797488356297`,
`deadline_ms: 1797488362515` (6218 ms later) and
`ended_at_ms: 1797488364249`. Links earlier entry
`2026-12-13-chatty-worker-idle-flake.md` (AB-140 / AB-194).

Outcome: the failure was a real supervisor race in
`crates/autobahn-client/src/supervisor.rs`, not a tight test timeout. When
`Probe::check` overruns `progress_every` (2 s vs 200 ms in the test; over
10 s — up to 20 s across file scan and git — vs 10 s in production),
`check.tick()` and then `deadline` are ready
alongside `child.wait()` after the worker exits. `tokio::select!` polled
without priority, ran more `Probe::check` calls against the already-exited
worker until `dl.at()` passed, then chose `deadline` over `child.wait()` and
reaped the zombie inside `term_then_kill` as `End::TimedOut`. Fixed in
`4c38f546`.

## Mechanism

In `worker_stage` (`crates/autobahn-client/src/supervisor.rs` before
`4c38f546`):

1. `a_printing_worker_is_not_stopped_when_git_is_slow` runs a worker that
   prints `tick 0`..`tick 14` every 0.3 s (~4.5 s total) with
   `idle_timeout_ms = 1500`, `progress_every_ms = 200` and
   `head_timeout_ms = 2000`.
2. Each `probe.check().await` takes 2 s, longer than `progress_every` (200 ms)
   and `idle_timeout` (1.5 s). Because `check` used
   `MissedTickBehavior::Delay` without resetting after `probe.check()`
   finished, `check.tick()` was already ready again 0 ms after every check
   returned.
3. The worker exited with code 0 around 4.5–5 s while the third `probe.check()`
   was blocked on `head_timeout`. When that check returned, `child.wait()` and
   `check.tick()` (and `poll.tick()`) were all ready in `tokio::select!`, which
   polls from a random branch without priority.
4. Picking `check.tick()` again saw `tick 14` (one last progress update), then
   picking `check.tick()` once more saw no new output from the dead worker and
   let `dl.at()` expire. Once `deadline` was also ready alongside
   `child.wait()`, picking `deadline` (after zero or more extra `check.tick()`
   calls — 4 s with zero extra, 6 s with one extra as in CI) ran one final
   `probe.check().await` with no progress, called `term_then_kill`, sent
   `SIGTERM` to the dead process group, immediately reaped the zombie via
   `child.wait()` (`Grace::Exited`, `"it exited after SIGTERM"`), and recorded
   `End::TimedOut`.
5. Independently, even if `deadline` fired while the worker was still alive, a
   worker that exited *during* `&mut deadline`'s `probe.check().await` hit the
   same path because nothing checked `child.wait()` / `child.try_wait()` during
   or after that check before calling `term_then_kill`.

## Reproduction

Unchanged build (`2ce5a9b0`) on macOS, running the `dispatch` test binary in
20-way parallel batches:

- First 20 runs of `a_printing_worker_is_not_stopped_when_git_is_slow`: 0/20
  failed, durations 8.28 s to 12.65 s for a 4.5 s worker.
- Next 80 runs (4 batches of 20): 1/80 failed (`run-36`: `worker timed out: no
  progress for 4 s, over its idle timeout of 1 s (idle_timeout_minutes); the
  last progress was output; it exited after SIGTERM`; `worker.log` had
  `tick 0..14`; `duration_ms: 12078`; `last_progress_ms: 1797490522777`;
  `deadline_ms: 1797490526798`; six consecutive 2 s `HEAD` timeouts in
  `supervisor.log`). Half of all runs (40/80) took >= 10 s because of extra
  checks after the worker exited (8–9 s: 11, 9–10 s: 29, 10–11 s: 6,
  11–12 s: 14, 12–13 s: 5, 13–14 s: 7, 15–16 s: 6, 17–18 s: 1, 21–22 s: 1).
- Deterministic regression test
  `a_worker_that_exits_during_a_slow_deadline_check_is_not_timed_out` (worker
  `sleep 3.2`, `idle_timeout_ms = 1000`, `head_timeout_ms = 3000`,
  `progress_every_ms = 10_000`) failed on `2ce5a9b0` with `worker timed out: no
  progress for 6 s, over its idle timeout of 1 s (idle_timeout_minutes); the
  last progress was started; it exited after SIGTERM`.

## What shipped

Commit `4c38f546`:

- `crates/autobahn-client/src/supervisor.rs` (`worker_stage`):
  - Check `child.try_wait().transpose()` at the top of the loop before
    `tokio::select!` so an already-exited worker is reaped before any ready
    timer runs.
  - Race `probe.check()` against `child.wait()` in a 2-arm `biased;`
    `tokio::select!` in both the `deadline` and `check.tick()` branches, so a
    worker exiting before or during a slow `HEAD` check ends immediately with
    its real exit status.
  - Call `check.reset()` after `probe.check()` finishes so overrunning checks
    wait a full `progress_every` before running again.
  - Check `child.try_wait().transpose()` right before stopping on `deadline`,
    `result_timer`, or `cancel_requested` in `poll.tick()`, so a simultaneous
    wakeup never misclassifies an exited worker.
  - Extracted `worker_exited` helper for the shared exit cleanup and status
    mapping.
- `crates/autobahn-client/src/supervisor.rs` (`watch_worker`):
  - Re-check `same_process` before recording `kill_reason = Some("timed_out")`
    after `probe.check().await`, closing the twin race on recovery watches.
- `crates/autobahn-client/tests/dispatch.rs`:
  - Kept `a_printing_worker_is_not_stopped_when_git_is_slow` unchanged.
  - Added `a_worker_that_exits_during_a_slow_deadline_check_is_not_timed_out`.

## Decisions

- Fix the supervisor loop rather than widening test timeouts. The timeout was
  not caused by the worker falling behind its 1.5 s idle limit; the worker had
  already finished all 15 ticks and exited, and production jobs with a slow
  `git rev-parse HEAD` hit the same exit-vs-timeout race.
- Check `child.try_wait()` and use a local 2-arm `biased;` `select!` around
  `probe.check()` rather than adding `biased;` to the outer `tokio::select!`.

## Ruled out

- Putting `biased;` on the outer `tokio::select!` in `worker_stage`: when
  `probe.check()` takes longer than `progress_every`, a biased outer `select!`
  would allow `check.tick()` to starve `poll.tick()` (`cancel_job` /
  `extend_job`) and `renew.tick()` (lease renewal). Reopen only if every timer
  branch is proven non-starving.
- Widening `idle_timeout_ms` or shortening `head_timeout_ms` in
  `a_printing_worker_is_not_stopped_when_git_is_slow`: would weaken the AB-194
  invariant (`head_timeout_ms > idle_timeout_ms`) and leave the supervisor
  race unfixed. Reopen only if a future failure occurs while the worker is
  still alive (shown by `worker.log` stopping before `tick 14`).

## Verification

At `4c38f546` on macOS:

- 20-way parallel sweep of `a_printing_worker_is_not_stopped_when_git_is_slow`:
  100/100 passed, 0/100 >= 10 s (6–7 s: 3, 7–8 s: 61, 8–9 s: 35, 9–10 s: 1;
  down from 8–22 s with 1/80 failure before).
- 20-way parallel sweep of
  `a_worker_that_exits_during_a_slow_deadline_check_is_not_timed_out`: 40/40
  passed (5–6 s: 14, 6–7 s: 26; failed deterministically before).
- AB-194 mutation check: changing `Probe::check`
  (`crates/autobahn-client/src/progress.rs`) to `return None;` on `head()`
  timeout made `a_printing_worker_is_not_stopped_when_git_is_slow` fail
  (exit 101: `worker timed out: no progress for 4 s, over its idle timeout of
  1 s (idle_timeout_minutes); the last progress was started; it exited after
  SIGTERM`, `worker.log` ended at `tick 12`).
- `cargo fmt --all -- --check`: pass.
- `cargo clippy --locked --workspace --exclude researcher --all-targets -- -D warnings`: pass.
- `ulimit -n 4096 && cargo test --locked -p autobahn-client --all-targets`:
  pass (881 passed, 0 failed, 4 ignored across all 22 test targets, including
  172/172 in `tests/dispatch.rs` and 228/228 in `tests/supervisor.rs`).
- Linux 3-CPU pi CI (`rack-ci/test`) not run here; runs on the PR.

## Left to do

- None. Reopen if `a_printing_worker_is_not_stopped_when_git_is_slow` fails
  again with `worker.log` incomplete (indicating CPU starvation of the running
  worker rather than an exit race).
