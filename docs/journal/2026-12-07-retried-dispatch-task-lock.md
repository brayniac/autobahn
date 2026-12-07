---
status: shipped
opened: 2026-12-07
updated: 2026-12-07
task: AB-132
branch: task/ab-132
prs: []
commits: [df8c344, 4d71d94]
---
# A retried dispatch refused while the recovery still held the task lock

## Goal

`a_retried_dispatch_after_an_interrupted_one_makes_one_job`
(`crates/autobahn-client/tests/interrupt.rs`, added by AB-121 in 42dcb82)
failed once on 2026-12-04 in a full `cargo test --workspace` run with
"WEB-1 already has a dispatch in progress on this machine" (from the AB-132
task body). The retry it tests is the behaviour AB-121 promised
([2026-12-04-interrupted-tool-calls.md](2026-12-04-interrupted-tool-calls.md)),
so a real retried dispatch could be refused the same way.

## Cause

The message is the refusal when the task lock is held and no unfinished
job is on the task (step 2 of `dispatch_with`,
`crates/autobahn-client/src/dispatch.rs`).

A recovery supervisor holds the job's `supervisor.lock` and the task lock
(fds 3 and 4, passed by `supervisor::start_recovery`). It writes `done`, then
releases the job's lock before the task lock: `Sup` declares `_lock` before
`task_lock`, so they drop in that order. For a few milliseconds the job reads
`done` with its lock free and the task lock is still held.

Captured runs used temporary instrumentation on the refusal path (not
committed). At the refusal it recorded each job's state, sampled the task
lock every 1 ms, checked whether each job owner's pid was alive, and read an
in-process counter that was set while `start_recovery` held its copy of the
task lock.

- On 693c06b, three captures. In each, the second client's start-up sweep was
  the finder, the job was `done` with owner `recovery`, and that pid was alive
  at every sample. The task lock was free 3.7, 4.0 and 7.4 ms after the
  refusal. In the capture with the counter, the in-process finder held no copy
  (`finder_holds=0`), so the holder was the recovery process (pid 26324).
- Those captures went through `settle_interrupted_dispatch`, which waited for
  `done` and a free job lock but not for the task lock. df8c344 added the
  task-lock wait there. It did not fix the failure: 7 refusals in 272 runs
  after it, at a higher machine load than the 693c06b runs (load average
  around 60 from other work on the machine).
- A capture on df8c344 showed no settle ran at all. The job was already
  `done` (ended 25 ms before the refusal) when the dispatch listed unfinished
  jobs, because the start-up sweep's recovery had finished first. The task
  lock was free 1.0 ms after the refusal.

So the gap is not specific to the settle path. Any dispatch that starts
within milliseconds of a job's end can find the task lock held with no
unfinished job.

## Measurements

Load for every row: 8 shell busy loops plus 8 concurrent copies of the whole
`interrupt` test binary (14 tests each) per round, on a 16-CPU Mac. Only this
test's result line is counted. The single test alone with 16 busy loops and
8 copies failed 0 of 56, so running the whole binary concurrently is what
exposes it. Other sessions shared the machine, so the load is not constant
between rows run at different times. The A/B row runs 4 copies of each build
in the same round to remove that.

| Build | Runs | Refused |
| --- | --- | --- |
| 693c06b, plus failure-path instrumentation, sequential | 272 (64 + 96 + 112) | 4 |
| df8c344 (settle-only wait), sequential | 272 | 7 |
| A/B batch 1, same rounds: 693c06b | 272 | 4 |
| A/B batch 1, same rounds: 4d71d94 | 272 | 0 |
| A/B batch 2, same rounds: 693c06b | 272 | 5 |
| A/B batch 2, same rounds: 4d71d94 | 272 | 0 |

The instrumentation in the first row runs only after the refusal, so it does
not change the race. In A/B batch 1, 4d71d94 had one other failure: `wait_job`
returned the job still `running` after its 60 s timeout
(`interrupt.rs:470`), in a copy whose 14 tests took 74 s. That is the
load slowing the worker past the test's timeout, not a refusal.

Batch 1 alone (4 against 0) is weak evidence: Fisher's exact test, two-sided,
gives p = 0.12. Both batches together give 9 of 544 refused on 693c06b and 0
of 544 on 4d71d94, p = 0.004. Batch 2 had no failures of any kind on
4d71d94.

## What shipped

- `Dispatcher::take_task_lock` (step 2): if the task lock is held, an
  unfinished job on the task is refused at once as before. With no
  unfinished job, the lock is retried every 100 ms for up to `TASK_LOCK_WAIT`
  (5 s), then refused with the same message as before (4d71d94).
- df8c344's task-lock wait in `settle_interrupted_dispatch` is reverted by
  4d71d94, since the step-2 wait covers that path too.
- Tests in `dispatch.rs`: `the_task_lock_is_waited_for_when_no_job_is_unfinished`
  (a `done` job, the task lock held, released after 500 ms; the take must
  wait and then succeed) and `a_held_task_lock_is_refused` (no job: refused
  after the wait; an unfinished job: refused at once, naming it). Mutation:
  making the retry refuse at once fails the first test with
  `Ok(Err(WEB-1 already has a dispatch in progress on this machine))`.
- `CHANGELOG.md`, Unreleased, Fixed.

## Decisions

- Wait at step 2 rather than in `settle_interrupted_dispatch`. The capture
  on df8c344 showed the job can be `done` before the dispatch looks, so no
  wait tied to a found job covers it.
- 5 s bound. The observed holds were at most 7.4 ms under load; the bound
  only adds delay when another dispatch holds the lock in its steps 2 to 5
  (it has no job yet), and after it writes its job the refusal names the job.

## Ruled out

- A wait only in `settle_interrupted_dispatch` (df8c344): refuted by the
  run and capture above.
- Reordering `Sup`'s fields (or the drops in `start_recovery`) so the task
  lock is released first. It closes the gap only while every holder keeps
  that order, and nothing checks the order. The wait is in the one place that
  refuses. Reopen if the 5 s wait is seen to expire with no other dispatch
  running.

## Left to do

- None for this task. A dispatch now takes up to 5 s longer to refuse when
  another dispatch of the same task holds the lock before writing its job.

## How to verify

```sh
cargo test -p autobahn-client --lib --locked -- task_lock
cargo test -p autobahn-client --test interrupt --locked
```
