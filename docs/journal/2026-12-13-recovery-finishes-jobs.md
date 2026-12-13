---
status: open
opened: 2026-12-13
updated: 2026-12-13
task: AB-52
branch: task/ab-52
prs: []
---
# Recovery finishes a dead supervisor's job (job supervisors, stage 2)

Status: open. The design is written in `docs/design.md`, "Stage 2: recovery
that finishes jobs (AB-52)", and waits for review and the owner's
agreement. Nothing is implemented.

## Goal

Stage 1 (`2026-12-01-job-supervisors.md`) recovers a job whose supervisor
died by killing what is left and releasing the task with no push
(`docs/design.md`, "Job supervisors", subsection 2). On 2026-12-13 a reboot
of the owner's Mac killed every supervisor. Four jobs in phase `finishing`
had a finished worker whose work stayed in the kept worktree while the task
went back to `ready` (named in the AB-52 task body). Stage 2 makes recovery
watch a live worker, run `finish`, push, release and upload.

## Decisions

- Owner decisions of 2026-12-01 carried from AB-48, listed in the design's
  stage-2 subsection.
- Lease ownership is decided from `get_task`'s history (design S1), because
  `lease_holder` ignores expiry (`TASK_SELECT`,
  `crates/autobahn-server/src/service/tasks.rs:13-24`) and body edits record
  `task_updated` without a state (`tasks.rs:465-471`).
- Every release by a job carries the note `autobahn job <id>`, so a later
  owner recognises its own release in the history (S1, S8).
- Recovery's deadlines use `CLOCK_UPTIME_RAW` / `CLOCK_MONOTONIC` values
  recorded in `state.json` (S6), so time asleep does not count, as for the
  live supervisor.

## Ruled out

- The f6de245 draft's re-claim condition "no `lease_holder`, newest handoff
  is `start_handoff`": it refuses the job's own expired, unswept lease and
  allows a re-claim after a body edit (review attempt
  01a23377-8ece-75f3-9f52-c61be097753c, findings 1 and 2). Reopen if the
  server's history stops recording `task_updated` for edits.
- Inferring a kill reason from an existing `cancel` file or a passed
  deadline (draft open question 3): it labels a worker that exited on its
  own. Reopen if `kill_reason` cannot be written before the signal.

## Left to do

- Owner answers to the design's S14 questions 1-5.
- Implement the design with the S13 test table, each mutation checked.
