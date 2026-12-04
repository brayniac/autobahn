---
name: lead-resume
description: Start a lead session on an autobahn project from the last lead's handoff — find and read the newest project doc "Lead handoff <date>", check job_status for every job and task it names and every task in review, review each finished job per the delegate skill (pickup, diff from the job's base, acceptance commands, review_attempt with its attempt id), merge it or send it back, keep running jobs watched, then make the dispatches the doc lists in order. Use when the person asks to resume, continue or take over as lead on a project, points at a lead handoff doc, or starts a session with "read the lead handoff". For resuming one task's work, use the autobahn skill; to end a lead session, use lead-suspend.
---

# lead-resume

The previous lead session wrote its state into a project doc with the
`lead-suspend` skill: jobs in flight, reviews in progress, decisions not
yet filed, the next dispatches and how the lead works on this project.
This skill reads that doc, checks it against the tracker and the job
supervisors, and carries on.

The doc was true when it was written. Jobs have finished since, and
someone may have merged, dispatched or edited tasks. Check each item
before acting on it.

## Tools

| Tool | Server | Use |
| --- | --- | --- |
| `list_docs` | autobahn | find the newest lead handoff |
| `read_doc` | autobahn | read it |
| `project_brief` | autobahn | open tasks by state, recent activity |
| `search_tasks` | autobahn | tasks in `review` or `in_progress` |
| `get_task` | autobahn | a task's state, latest handoff and history |
| `job_status` | autobahn-client | a job's state, or every job on this machine |
| `wait_job` | autobahn-client | wait for a job, up to 10 minutes per call |
| `list_attempts` | autobahn | attempt ids and base commits for a task's worker runs |
| `pickup` | autobahn-client | check out a worker's commit to review it |
| `review_attempt` | autobahn | record the verdict on a worker's run |
| `complete_task` | autobahn | finish a task after review and merge |
| `checkpoint` | autobahn-client | send a task back with a handoff listing the findings |
| `dispatch` | autobahn-client | start the next listed dispatch |

## 1. Find the doc

If the person named a doc, read that one. Otherwise `list_docs` for the
project and take the doc under `handoffs/lead-` with the latest date in
its path; if two share a date, the later `updated_at`. `read_doc` it.

If there is none, say so and orient from `project_brief` alone.

## 2. Build the list to check

Collect, without duplicates:

- every job and task in the doc's "Jobs running", "Finished, not
  reviewed" and "Reviews in progress";
- every task in `review` or `in_progress` (`search_tasks` with those
  states; `project_brief` can be too large to read whole);
- every job of this project in `job_status` with no job id (unfinished, or
  finished in the last 24 hours). Its task key starts with the project's
  key. Leave other projects' jobs alone, as the doc's list of them says.

## 3. Handle each item

For each, `job_status` (or `get_task` when no job on this machine ran it):

- **Running.** Keep it watched until it ends: a `wait_job` call in the
  foreground, or a background agent or task that waits on it and reports
  back. Do not end a turn with a job nothing watches.
- **Finished, succeeded.** The task is in `review`. Review it per the
  `delegate` skill, section 2: `pickup`, read the diff from the job's
  `base_commit`, check every claim in the worker's handoff, run the
  acceptance commands, run the project's review procedure, and record
  `review_attempt` with the job's attempt id. Use the doc's "Check in
  review" notes. Then merge per "How the lead works here" and
  `complete_task`, or `checkpoint` with `release` and a handoff whose Left
  to do lists each finding.
- **Finished, failed, timed out or canceled.** Read the task's latest
  handoff (`get_task`). Record `review_attempt` with `reject` if the
  attempt exists. Re-dispatch per the dispatch policy, or leave it with a
  note if the failure needs the person.
- **Review in progress.** Check the PR head is still the one the doc says
  was reviewed. If it moved, the review must be run again on the new head.
  Otherwise carry on from the findings listed.
- **In `review` with no job.** The attempt id and base commit are in
  `list_attempts`. Review it as above.
- **In `in_progress` with a lease nobody in the doc holds.** Someone else
  is working on it. Leave it.

## 4. Continue the dispatches

Take "Next dispatches" in order. For each, check with `get_task` that it is
still `ready` and that whatever it waits on has merged. Correct a stale
task body with `update_task` before dispatching it. Keep each new job
watched as in step 3. Items in "Decided, not filed" become tasks when they
are next to matter.

Ask the person each question in "Questions for the person" when it next
matters, stated in full with its options. Do not refer them back to the
doc.

## 5. Tell the person

Report what was reviewed, merged, sent back and dispatched, with task
refs, PR numbers and job ids.

A skill cannot rename the session. In Claude Code, give the person the
command to name it after the project, for example `/rename AB`; it is a
built-in command that only they can run.

When this session ends, write the next handoff with `lead-suspend`.
