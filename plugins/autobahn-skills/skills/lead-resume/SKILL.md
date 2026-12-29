---
name: lead-resume
description: Start a lead session on an autobahn project from the last lead's handoff — find and read the newest project doc "Lead handoff <date>", check job_status for every job and task it names and every task in review, check open or unselected attempt groups with list_groups and get_group, review each finished job not yet reviewed per the delegate skill (pickup for single jobs, or detached worktree without pickup for attempt groups, diff from the job's base, acceptance commands, review_attempt with its attempt id), select the winning attempt with select_attempt before merging any group attempt, merge or send back, keep running jobs and groups watched, then make the dispatches the doc lists in order (alternating worker order between groups) and groom the backlog — promote open, unproposed `backlog` tasks that nothing gates to `ready`, at most five per session — before working the research inbox. Use when the person asks to resume, continue or take over as lead on a project, points at a lead handoff doc, or starts a session with "read the lead handoff". For resuming one task's work, use the autobahn skill; to end a lead session, use lead-suspend.
---

# lead-resume

The previous lead session wrote its state into a project doc with the
`lead-suspend` skill: jobs in flight, tasks it held, reviews in progress,
decisions not yet filed, the next dispatches and how the lead works on
this project. This skill reads that doc, checks it against the tracker and
the job supervisors, and carries on.

The doc was true when it was written. Jobs have finished since, and
someone may have merged, dispatched or edited tasks. Check each item
before acting on it.

## Tools

| Tool | Server | Use |
| --- | --- | --- |
| `list_docs` | autobahn | find the newest lead handoff |
| `read_doc` | autobahn | read it |
| `project_brief` | autobahn | open tasks, recent activity |
| `search_tasks` | autobahn | tasks in `review` or `in_progress`; open tasks labelled `needs-owner` |
| `get_task` | autobahn | a task's state, latest handoff and history |
| `update_task` | autobahn | add or remove the `needs-owner` label; record an owner's answer in a task body; promote a groomed `backlog` task to `ready` |
| `log_progress` | autobahn | the note saying why a promoted task is workable now |
| `job_status` | autobahn-client | a job's or attempt group's state, or every job in this client's state directory |
| `wait_job` | autobahn-client | wait for a job or attempt group; keep each call under 120 s in Claude Code |
| `cancel_job` | autobahn-client | stop a job, or pass a group id to abandon the group and stop its running job |
| `whoami` | autobahn | your own actor, to tell your leases from others' |
| `list_attempts` | autobahn | attempt ids, base commits and existing reviews for a task's worker runs |
| `list_groups` | autobahn | attempt groups for this project, newest inserted first (by row id), with their slots |
| `get_group` | autobahn | one attempt group's slots, attempts (`code`, `slot`, `sibling_refs`, newest `verdict`) and newest `selection` |
| `add_group_jobs` | autobahn | add planned slots or re-run a job with `replaces` (prefer `dispatch` with `group` and `workers`) |
| `abandon_group` | autobahn | abandon an open or unselected finished group with a `reason` (or use `cancel_job` with the group id) |
| `pickup` | autobahn-client | check out a worker's commit to review a single-worker job (do not use for attempt-group branches) |
| `review_tier` | autobahn-client | the review depth (T0, T1, T2) of a worker's run, from its diff |
| `review_attempt` | autobahn-client | record the verdict on a worker's run, with the reviewer subagent's usage (`reviewer_agent_id`) |
| `select_attempt` | autobahn-client | record which attempt of a finished or abandoned attempt group goes forward, with its `ranking` and `reason` |
| `complete` | autobahn-client | finish a task after review and merge, and delete its merged branches (and selected group's branches) |
| `complete_task` | autobahn | finish a task with no git repository |
| `checkpoint` | autobahn-client | send a task back with a handoff listing the findings |
| `dispatch` | autobahn-client | start the next listed single or attempt-group dispatch, or advance/extend a group |
| `record_lead_usage` | autobahn-client | start recording this session's token usage for the project; renews the lead lease |
| `claim_lead` | autobahn | take the project's lead lease (step 0) |
| `renew_lead` | autobahn | keep the lead lease; a refusal means it is lost |
| `lead_demand` | autobahn | the project's `allow_merge` setting, unattended |
| `ask_owner` | autobahn | file an owner question, unattended |
| `get_question` | autobahn | one owner question's state and answer |
| `apply_answer` | autobahn | mark an answered owner question applied |

`search_tasks` and `project_brief` return a brief by default (ref, title,
state, priority, assignee, lease holder and a 200-character body excerpt);
pass `detail: "full"` when you need a body or acceptance criteria, or use
`get_task`. `job_status` with no job id lists jobs without handoff bodies;
pass the job id for one job's handoff. Write tools return ids, state and
lease, not the text you sent.

## Stopping a process

Do not use `pkill -f` or `killall`. Other jobs' workers and builds run on
this machine, and a pattern or a program name can match them: a worker
whose command puts `{prompt}` in its arguments carries its whole prompt
there, so `pkill -f "autobahn/pre-handoff"` meant for your own gate run
kills every such worker (AB-2359). Stop only the processes you started, by
the process ids you started them with, or with `cancel_job` for a job.

## 0. Claim the lead lease

Before anything else, take the project's lead lease with `claim_lead`, so
no other lead session reviews, merges or dispatches here at the same time.
Read `AUTOBAHN_LEAD_SESSION`, `AUTOBAHN_LEAD_CLIENT` and
`AUTOBAHN_LEAD_UNATTENDED` with the shell tool (`echo`).

- `session`: `AUTOBAHN_LEAD_SESSION` when it is set. Otherwise this
  session's own id: under pi `$PI_SESSION_ID`; in Claude Code, make step 1's
  `record_lead_usage` call first and use the `session_id` its result names.
- `client`: `AUTOBAHN_LEAD_CLIENT` when it is set; otherwise leave it out.
- `scope`: leave it out, unless the person leads one topic (for example
  `memory`); then pass that scope here, to `renew_lead` and to
  `release_lead`.

`renew_lead` and lead-suspend's `release_lead` take the same session id.

If the claim is refused because another session holds the lease, say who
holds it (holder and session), since when, and its client if it names one.
A lease with a client is an automatic lead: give the attach command, which
`autobahn-client leads` on that client prints (`tmux -S <socket> attach -t
lead-<KEY>`). Then stop, unless the person asks to force: then claim again
with `force: true` (recorded as `forced_over`); the other session finds the
lease lost at its next renewal and suspends. Unattended, never force.

If the server has no `claim_lead` tool (a server older than the lease),
say the session runs without a lead lease and carry on; skip the renewals
below. Unattended, suspend instead.

### Keeping the lease

The lease expires 30 minutes after the last claim or renewal.
`record_lead_usage` renews it when it records the lease's session, and its
result's `lease_renewed` says whether it did. Call `renew_lead` (project,
session, scope if any) before each merge, `select_attempt` and `dispatch`,
after any wait or review that took more than 20 minutes, and whenever a
`record_lead_usage` result says `lease_renewed: false`.

**A refused renewal means the lease is lost**: another session forced it
over, or it expired. Start nothing more, not even the step in hand: write
the handoff with `lead-suspend` at once and stop.

## 1. Find the doc

First call `record_lead_usage` with the project key. It records this
session's token usage so far as a project-level row, with that of its
subagents (reviewers, watchers, searches) other than what a review has
already recorded, and from then on the client records it again every 30
minutes without blocking a turn.

Under pi, pass `session_id` on the call: run `echo $PI_SESSION_ID` with the
shell tool and use the result. pi does not give its MCP servers the session
id, so a call without it fails.

In Claude Code the session id defaults to the session making the call; pass
`session_id` only if the call says it is missing or the note below applies. If the call fails, say
so and carry on; lead-suspend records it again. At the start of a session
0 windows is normal when the session has not made a model call yet.
A call with no `session_id` records the session whose transcript holds
the call, found by the tool-use id Claude Code sends with it, so it follows
`/clear`; the result's `session_id` names the session recorded, and
`switched_from` names the one the client started with when they differ.
When the note says the call carried no tool-use id, or that no transcript
or several hold it, the client recorded the session it started with; if
the note also says nothing new and its `latest message at` time is before
this session's recent turns, that id is stale. Call it again with `session_id` set to the current
session's id. The id is the file name
(without `.jsonl`) of the transcript under
`<profile>/projects/<this directory's entry>/` that contains this call's
result note (grep the directory for the note's text), where `<profile>` is
`CLAUDE_CONFIG_DIR`, else `~/.claude`. Do not take the newest file: another
session open in the same directory may have written it. If no file or more
than one matches, ask the person for the session id.

If the person named a doc, read that one. Otherwise `list_docs` for the
project and take the doc under `handoffs/lead-` with the latest date in
its path. `read_doc` it.

A doc written by hand or before this skill may use other section names
(for example "Running jobs" or "Owner decisions still open"); map them to
the sections below by content.

If there is none, say so and orient from `project_brief` alone.

## 2. Ask the owner what is waiting on them

Unattended (`AUTOBAHN_LEAD_UNATTENDED=1`), follow "Owner questions" in
`references/unattended.md` instead. Otherwise, before dispatching anything:

A lead never leaves `needs-owner` on a task without a question record.
When nobody watches the session, an owner decision is asked with
`ask_owner`, which adds the label itself; adding the label for a question
that was never asked is forbidden. A needs-owner task with no question
record is converted on sight: a decision becomes an `ask_owner` question
with options and a recommendation; a task waiting only on the owner's own
action, or a dated reminder, loses the label (the task body keeps the
action). The one labelled state without an open question: an answered
question was applied and the remaining step is the owner's own — then
`apply_answer` with a note whose first line states that step, and re-add
the label (`update_task`); the web inbox shows the line as a "Waiting on
you" to-do.

1. `search_tasks` for the project with `label: "needs-owner"` and no
   `states` (it then returns only open tasks), and `get_task` each one.
   One with no question record is converted on sight as above; attended, a
   decision is asked in step 3 rather than filed. Leave out blocked tasks:
   the owner cannot act on one until it is unblocked, and the overview does
   not count it. It comes back in this search at the first resume after it
   is unblocked, and is asked about then.
2. Add each owner question in the doc's "Questions for the person" and
   "Tasks labelled needs-owner" sections that is not on one of those tasks
   and whose task is not blocked.
3. Ask the owner about each one now, stated in full with the options and
   your recommendation (AskUserQuestion in Claude Code). Do not refer them
   to the doc or the task.
4. Record each answer on its task (`update_task`: the answer in the body,
   and `needs-owner` removed from `labels`; the call replaces the whole
   label list, so pass the others). A question with no task gets its answer
   written where the work that depends on it will read it: the task it
   concerns, or a new task.
5. A question the owner defers is filed with `ask_owner` (question,
   context, options, recommendation) when it has no question record yet,
   so the label stays backed by an open question they can answer in the
   web inbox later. Do not dispatch work that depends on a deferred
   answer.

## 3. Build the list to check

Collect, without duplicates:

- every job and task in the doc's "Jobs running", "Finished, not
  reviewed", "Attempt groups", "Tasks this session holds" and "Reviews in
  progress";
- every open, abandoning, unselected, or selected-unmerged attempt group on
  an open task from `list_groups` with `project: "<KEY>"` (returned newest
  inserted first, by row id). For each group, call `get_group(group)` and
  `job_status(job: "<group id>")` to read current per-slot states, jobs,
  branches, attempts, review verdicts, `sibling_refs`, `needs_lead` and
  `selection`;
- every task in `review` or `in_progress` (`search_tasks` with those
  states; `project_brief` can be too large to read whole);
- every job of this project in `job_status` with no job id: jobs in this
  client's state directory that are unfinished or finished in the last 24
  hours, reviewed or not. Its task ref is `<KEY>-<number>` for this
  project's key (`AB-12` for `AB`, not `ABC-12`). Leave the jobs in the
  doc's "Other projects' jobs on this machine" alone.
- every parked experiment task: `search_tasks` with `states: ["blocked"]`
  and `label: "experiment"`, and the latest handoff of each
  (`list_handoffs` with `limit: 1`) that has
  `autobahn-park: systemslab <id>` lines.

## 4. Handle each item

First, for each finished job and each task in `review`: `get_task` and
`list_attempts`. Skip it if the task is `done` or `canceled`, or if another
session holds its lease: `lease_session_id` is set and is not your session
id. Your own actor in another session counts (an attended lead and an
unattended one share an actor token), and so does a job id, which is a
dispatched job's supervisor holding it. `pickup` refuses a lease another
session of your actor holds, naming that session and its latest progress
note; pass `take_over: true` only when that session has stopped, never
unattended. If the task has an `open`, `abandoning`,
unselected, or unmerged attempt group, handle it under the **Attempt group**
bullets below rather than calling `pickup` (do not skip an earlier slot just
because a later slot's job or attempt exists on the task). Otherwise, for a
single-worker job, skip it if a later job or attempt exists for the task;
if not, handle it below, even if its attempt already has a review:

- **Attempt group `open` or `abandoning`.** Do not call `pickup` and never
  merge any attempt while the group is open or abandoning. Keep the group
  watched with `wait_job(job: "<group id>")` (keep `timeout_seconds` under
  120 in Claude Code) or a background watcher. If `job_status(job: "<group
  id>")` shows `needs_lead` (a slot had `start_failures`, the resume pass
  stopped on a refusal, a `claimed` slot stalled, or `[resume]
  interval_minutes = 0`), fix the cause and advance with `dispatch(task,
  group: "<group id>")`, re-run a failed or stalled slot with
  `dispatch(task, group, workers: [w], replaces: "<job id>")`, or abandon
  the group with `cancel_job(job: "<group id>")` (or `abandon_group` with a
  custom reason).
- **Attempt group `finished` (or `abandoned` with attempts), not yet
  selected.** Never merge a group attempt before `select_attempt`. Read
  `get_group(group)` for every slot's job, attempt id, `code.branch`
  (`task/<ref>-<group id>-<job id>`, lowercase `<ref>`), outcome,
  `sibling_refs` and verdict:
  - On a `finished` group, if a slot failed for a reason outside the worker
    and should be re-run before selecting, call `dispatch(task, group,
    workers: [w], replaces: "<job id>")` (an `abandoned` group refuses new
    slots).
  - For each succeeded, non-replaced attempt without a review, review it per
    the `delegate` skill's `references/attempt-groups.md`, section 3.2:
    fetch and check out `code.branch` in a detached worktree without
    `pickup`, diff against `base_commit`, run `review_tier` and acceptance
    commands, inspect any non-`server` `sibling_refs` trajectory while it is
    still on disk, and record `review_attempt`.
  - Once every succeeded, non-replaced attempt has a review (and no lease is
    held on the task), call `autobahn-client`'s `select_attempt` (per
    `delegate` `references/attempt-groups.md`, section 3.3). With three or
    more accepted attempts, pass `ranking` covering all accepted attempts. If
    `select_attempt` reports a newer counting group, follow its next step; if
    `get_task` showed a newer group abandoned with no attempt, `select_attempt`
    names the earlier selectable group (or inspect `list_groups(task: "<ref>")`).
- **Attempt group selected, chosen attempt not yet merged.** Do not record
  another selection unless overturning the choice. If `chosen` is an attempt
  id, open, review and merge the PR from its `code.branch`
  (`task/<ref>-<group id>-<job id>`, lowercase `<ref>`), then call `complete`
  (state `done`) so `autobahn-client` deletes the chosen and not-chosen group
  branches and clean worktrees (check `git.warnings`). If `chosen` is `null`,
  the task is in `ready`; dispatch a new group (alternating worker order),
  dispatch a single worker, or `pickup` the task.

- **Running.** Keep it watched until it ends: `wait_job` in the foreground
  with `timeout_seconds` under 120, repeated (the `delegate` skill,
  section 1, step 4), or a background agent or task that waits on it and
  reports back. Do not end a turn with a job nothing watches.
- **Finished, succeeded, task in `review`, attempt not yet reviewed.**
  Review it per the `delegate` skill, section 2: `pickup`, read the diff
  from the job's `base_commit`, check every claim in the worker's handoff,
  run the acceptance commands, call `review_tier` and run the review at
  its `use_tier` per the doc's "How the lead works here", and record the
  client's `review_attempt` with the job's attempt id, the tier as `tier`,
  and the reviewer subagent's agent id as `reviewer_agent_id`. Use the doc's "Check in review" notes. Then merge per "How the lead
  works here" and `complete`, or `checkpoint` with `release` and a
  handoff whose Left to do lists each finding.
  The review includes the worker's Open questions, sorted as the
  `delegate` skill, section 2, step 4 says: leave a question the next
  worker or an experiment answers; answer one you can in the task body or
  the next dispatch; ask the owner now about one only they can answer,
  labelling the task `needs-owner` (unattended, `ask_owner` files the
  question and adds the label itself), then record the answer and remove
  the label.
- **In `review`, attempt already reviewed.** The verdict was recorded
  and not acted on. Do not record another review. Carry it out: for
  accept, merge per "How the lead works here" and `complete`; for
  reject, `pickup` and `checkpoint` with `release` and a handoff listing
  the review's findings.
- **Finished, failed, timed out or canceled.** Handle it as the
  `delegate` skill, section 1, step 6 says. If the attempt is not yet
  reviewed and has work, review it per section 2 before recording a
  verdict. Then re-dispatch per the dispatch policy, or leave it with a
  note if the failure needs the person.
- **Review in progress.** Check the PR head is still the one the doc says
  was reviewed. If it moved, run the review again on the new head.
  Otherwise carry on from the findings listed.
- **In `review` with no job.** The attempt id and base commit are in
  `list_attempts`. Review it as above.
- **Listed under "Tasks this session holds".** The previous lead's lease
  expires 30 minutes after its last progress, and `pickup` refuses a live
  lease held by another session, even your own actor's. If the lease is
  live and the doc shows its session suspended, pass `take_over: true`
  attended; unattended, wait for it to expire instead, and handle the task
  then. Once no live lease stands (or after the takeover), `pickup` it and
  continue what the doc lists for it. If it was released with a
  checkpoint, read that handoff.
- **Parked experiment task.** Check each id in its park lines with the
  SystemsLab `get_experiment` tool. If any is not in a terminal state
  (`success`, `failure`, `error`, `cancelled`, `timeout`), leave the task.
  If every one is, and the task has no job in `job_status`: when the
  project is in client.toml's `[resume.projects]` this client dispatches it
  within `[resume] interval_minutes` (5 by default) of starting, so check
  again after that; when it is not listed, `dispatch` it yourself to the
  worker the project uses for experiments. `dispatch` refuses a task that
  already has a job, so this and the client's check cannot both start one.
  The method review of the parked attempt is due either way (the
  `experiment` skill, "Reviewing a parked attempt").
- **In `in_progress` and not listed under "Tasks this session holds".**
  Another session holds it, perhaps of your own actor. Leave it.

## 5. Continue the dispatches

Take "Next dispatches" in order. For each, check with `get_task` that it is
still `ready` and that whatever it waits on has merged. Correct a stale
task body with `update_task` before dispatching it. When dispatching a new
attempt group, alternate the order of `workers` relative to the previous
group (check the handoff doc's "Attempt groups" / "Next dispatches" or
`list_groups` for which worker ran in slot 0 last) so neither worker is
always the earlier slot. Keep each new job or group watched as in step 4.
Items in "Decided, not filed" become tasks when they are next to matter.

### Groom the backlog

When every listed dispatch is made or waits on something, and no finished
job is left to review, groom the backlog before the research inbox (running
jobs do not hold it up). List it with `search_tasks`: `project`,
`states: ["backlog"]`, `proposed: false`, `limit: 500` (the default is
50). Skip a task in the handoff's "Backlog, gated" whose gate still stands:
check the gate, not the body; that does not count toward the 20 below.
Take the rest by priority and check what gates each, citing what you
checked:

- a dependency named in the body or the project summary that has not
  merged;
- an owner gate: spend, hardware, or the `needs-owner` label (a question
  or an action);
- phase ordering: the task belongs to a later phase than the open work;
- an explicit decision to defer it, in the body, a note or a doc.

Promote a task nothing gates: a `log_progress` note saying why it is
workable now and what was checked, then `update_task` with
`state: "ready"`. List it in the suspend handoff's "Next dispatches" with
a worker suggestion. The listing alone does not start the next lead: after
a clean suspend the client ignores dispatches listed before it. With
`ready_aged` on, it is demand a threshold after the promotion, bounded
by the five-promotion cap, `min_gap_minutes` and `max_sessions_per_day`.
List every other task you checked in "Backlog, gated" with its gate, or as
"undecided" with its question id or "not asked"; the next session asks
about the "not asked" ones first.

Stop after five promotions or 20 tasks checked; the next session goes on
from there. Never promote a `proposed` task: accepting one is
`accept_task`, which needs `can_accept`. If you cannot decide a gate, ask
the owner (unattended, `ask_owner`), at most three such questions per
session, and leave the task parked. "Groomed" means this session's pass is
done or has reached a limit.

### The research inbox

When the backlog is groomed and nothing else waits on the lead, work the
project's research inbox (open tasks labelled `research-flag`)
with the `research` skill.

Step 2 asked the person every owner question whose task is not blocked.
Ask any other question in "Questions for the person" when it next matters,
stated in full with its options. Do not refer them back to the doc. An owner question that comes
up during the session is handled as the review in step 4 says: ask now,
labelling the task `needs-owner` (unattended, `ask_owner` files the
question and adds the label itself).

## 6. Tell the person

Report what was reviewed, selected, merged, sent back and dispatched, with
task refs, PR numbers, group ids and job ids.

A skill cannot rename the session. In Claude Code, give the person the
command to name it after the project, for example `/rename AB`; it is a
built-in command that only they can run.

When this session ends, write the next handoff with `lead-suspend`.

## Unattended

When `AUTOBAHN_LEAD_UNATTENDED=1`, the client started this session and
nobody watches it. Read `references/unattended.md` in this skill's
directory at step 0 and follow it for the whole session; it overrides the
steps above where they differ. In short:

- no AskUserQuestion: file each owner question with `ask_owner` (question,
  context, 2 to 8 options with ids, a recommendation), which adds the
  `needs-owner` label itself — never add the label without asking; step 2
  lists open questions in the handoff instead of asking, carries out
  answered ones and marks each with `apply_answer`, and converts a
  needs-owner task with no question record on sight; work that depends on
  an open question is not dispatched;
- merge only when `lead_demand`'s `settings.allow_merge` is true and the
  PR has a recorded accepting review and green CI; otherwise list it under
  "Ready to merge" in the handoff;
- nothing on the reference's may-not list: no tag or release, no direct
  push, no config, tracker-settings or lead-settings change, no accepting
  what needs an owner, never answering its own questions, no new line of
  work but aged ready tasks in a `ready_aged` project (its "Ready-aged
  tasks"), nothing outward beyond PRs on the project's repository;
- when the backlog is groomed and only running jobs, open owner questions
  or blocked tasks remain, suspend with `lead-suspend` (one wait of at most
  10 minutes first), then end your turn; the client exits the CLI
  (`/exit`).

If the owner attaches to the session and says they are there, treat the
rest of the session as attended.
