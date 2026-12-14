---
status: open
opened: 2026-12-14
updated: 2026-12-14
task: AB-518
branch: task/ab-518
prs: []
---
# Attempt groups: one task, several workers, one base, a recorded choice

## Goal

Let a lead dispatch one task to several workers from one base commit with
one prompt, and record which attempt won and why, so that a model trial no
longer needs a twin task per problem and the attempts become preference
data. Design only in this entry; the implementation tasks are listed in
`docs/attempt-groups.md`.

Outcome open: the design is written and waits for a `/cs:review` and the
owner's approval.

## Prior work

- `docs/design.md` "Exporting" already says same-prompt pairs cannot come
  from the client, because each job's handoff goes into the next job's
  prompt. The design removes that cause for jobs in one group.
- `2026-11-30-concurrent-dispatch-warnings.md` (shipped) and AB-193 (open)
  cover branch-config warnings between concurrent jobs. Group jobs always
  run concurrently in one repository, so AB-193 is listed as a dependency.
- No `no-go` entry covers multi-worker dispatch
  (`grep -rli 'twin\|several workers' docs/journal/` matched none on
  2026-12-14).

## Decisions (proposed, for the owner)

- Group lease held by the dispatching actor, with one job lease per job.
  No task lease while a group runs is ruled out: every check that keeps a
  second actor off a task reads `tasks.lease_actor_id`
  (`docs/attempt-groups.md` section 1).
- Group handoffs are not the task's current handoff until a selection
  writes one, so the last job to end does not become the next base.
- Each group job's branch is `task/<ref>-<job id>` from the base commit;
  no group job pushes to `task/<ref>`. The job-branch record rule already
  matches that name (`docs/design.md`, "Shared repository state").
- The task moves to review when the last job ends.
- `select_attempt` is a separate call from `review_attempt`, with a ranking
  in tiers; a first tier of more than one is a tie.
- No per-job seed or temperature: neither `pi --help` nor `claude --help`
  offers one (checked 2026-12-14). Reopen condition in the doc, section 6.
- No linking of existing `trial-twin` tasks: twins differ in ref and title,
  so they share no prompt and cannot form a group or a pair.

## Ruled out

- No task lease while a group runs (above).
- Moving the task to review when the first job ends: a reviewer would have
  to claim a task other jobs still push to.
- Group dispatch for experiment tasks: park and resume re-dispatch one job.
  Reopen when a trial compares experiment workers.

## Left to do

- `/cs:review` of the design, owner approval.
- File the eight implementation tasks in the doc's last section.
