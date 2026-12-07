---
status: shipped
opened: 2026-12-07
updated: 2026-12-07
task: AB-132
branch: task/ab-132
prs: []
commits: [d6db8de, afc8378]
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
(fds 3 and 4, passed by `supervisor::start_recovery`). A recovery or
supervisor writes `done` before it exits and closes the task lock, so a
dispatch that starts just after a job ends can find the task lock held with
no unfinished job. Step 2 (`unfinished_on_task`) reads only `phase` from
state.json and never looks at the job lock, so the window it sees runs from
`recover_main` saving `done` (`crates/autobahn-client/src/supervisor.rs`) to
the process closing `Sup.task_lock`. The order in which `Sup` drops `_lock`
and `task_lock` does not change that window.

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
  `done` and a free job lock but not for the task lock. d6db8de (on the PR
  branch; df8c344 before the rebase) added the
  task-lock wait there. It did not fix the failure: 7 refusals in 272 runs
  after it, at a higher machine load than the 693c06b runs (load average
  around 60 from other work on the machine).
- A capture on d6db8de showed no settle ran at all. The job was already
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
| d6db8de (settle-only wait), sequential | 272 | 7 |
| A/B batch 1, same rounds: 693c06b | 272 | 4 |
| A/B batch 1, same rounds: afc8378 | 272 | 0 |
| A/B batch 2, same rounds: 693c06b | 272 | 5 |
| A/B batch 2, same rounds: afc8378 | 272 | 0 |

The instrumentation in the first row runs only after the refusal, so it does
not change the race. In A/B batch 1, afc8378 had one other failure: `wait_job`
returned the job still `running` after its 60 s timeout
(`interrupt.rs:470`), in a copy whose 14 tests took 74 s. That is the
load slowing the worker past the test's timeout, not a refusal.

Batch 1 alone (4 against 0) is weak evidence: Fisher's exact test, two-sided,
gives p = 0.12. Both batches together give 9 of 544 refused on 693c06b and 0
of 544 on afc8378, p = 0.004. Batch 2 had no failures of any kind on
afc8378.

## What shipped

- `Dispatcher::take_task_lock` (step 2): if the task lock is held, an
  unfinished job on the task is refused at once as before. With no
  unfinished job, the lock is retried every 100 ms for up to `TASK_LOCK_WAIT`
  (5 s), then refused with the same message as before (afc8378).
- d6db8de's task-lock wait in `settle_interrupted_dispatch` is reverted by
  afc8378, since the step-2 wait covers that path too.
- Tests in `dispatch.rs`: `the_task_lock_is_waited_for_when_no_job_is_unfinished`
  (a `done` job, the task lock held, released after 500 ms; the take must
  wait and then succeed) and `a_held_task_lock_is_refused` (no job: refused
  after the wait; an unfinished job: refused at once, naming it). Mutation:
  making the retry refuse at once fails the first test with
  `Ok(Err(WEB-1 already has a dispatch in progress on this machine))`.
  `a_held_task_lock_is_refused` bounds its first call with a 2 s timeout, so
  a mutant that never stops waiting fails instead of hanging. Mutation:
  making the wait never expire fails it with `the wait did not end:
  Elapsed(())` after 2 s.
- Test `a_job_written_during_the_wait_is_refused_at_once`: the lock held,
  a `Running` job written 300 ms into a 5 s wait; the refusal must name it
  within 1 s. Mutation: scanning only on the first iteration fails it; the
  wait ran the full 5 s and refused with "already has a dispatch in
  progress".
- `docs/design.md`, subsection 1 step 2 and subsection 5, describe the retry.
- `CHANGELOG.md`, Unreleased, Fixed.

## Decisions

- Wait at step 2 rather than in `settle_interrupted_dispatch`. The capture
  on d6db8de showed the job can be `done` before the dispatch looks, so no
  wait tied to a found job covers it.
- 5 s bound. The observed holds were at most 7.4 ms under load; the bound
  only adds delay when another dispatch holds the lock in its steps 2 to 5
  (it has no job yet), and after it writes its job the refusal names the job.
- If another dispatch holds the lock and its job reaches `done` within the
  5 s, the waiting dispatch now proceeds and makes a job. Before, it was
  refused. This matches calling dispatch again 5 s later, which was always
  allowed, so it is accepted.

## Ruled out

- A wait only in `settle_interrupted_dispatch` (d6db8de): refuted by the
  run and capture above.
- Reordering `Sup`'s fields so the task lock drops first: does not close the
  window step 2 sees, because step 2 checks `done` in state.json, which is
  written before either lock is released. It would only narrow the gap seen
  by `settle_interrupted_dispatch`, which waits on the job lock. Reopen if
  step 2 starts checking the job lock.
- Releasing the task lock before writing `done`: opens the reverse window,
  where step 3 finds an unfinished job whose lock is held, and refuses it.
  Reopen if step 3 stops refusing an unfinished job whose lock is held.

## Left to do

- None for this task. A dispatch now takes up to 5 s longer to refuse when
  another dispatch of the same task holds the lock before writing its job.

## How to verify

```sh
cargo test -p autobahn-client --lib --locked -- task_lock a_job_written_during_the_wait
cargo test -p autobahn-client --test interrupt --locked
```
