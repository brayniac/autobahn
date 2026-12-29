---
name: lead-suspend
description: Stop a lead session on an autobahn project so the next lead session can carry on — start no new dispatch, pickup, selection or merge, do not wait on jobs, and write the project doc "Lead handoff <date>" listing every job still running or finished but unreviewed (job id, task, worker, attempt, base commit, what to check), every open, unselected or unmerged attempt group (group id, task, state, per-slot jobs/branches/reviews, selection status and worker order), tasks the session holds, reviews in progress with their findings so far, decisions not yet filed as tasks, the next dispatches in order, and how the lead works on this project. Use when the person running a lead session (the agent that triages, dispatches, reviews and merges a project's tasks) says they are closing, suspending or ending it, asks for a lead handoff, or the session is about to run out of context while jobs are in flight. For handing off one task's work, use the autobahn skill; to start the next lead session, use lead-resume.
---

# lead-suspend

A lead session dispatches tasks to headless workers, reviews what they
return and merges it. Its state is spread over the tracker, the job
supervisors on this machine, and what the session has decided and not
recorded. The jobs keep running after the session ends (each has its own
supervisor process); the unrecorded decisions do not. This skill writes
them into one project doc, which the `lead-resume` skill reads in the next
session.

Handing off a single task is the `autobahn` skill's checkpoint. This skill
is for the lead's view across tasks.

## Tools

| Tool | Server | Use |
| --- | --- | --- |
| `job_status` | autobahn-client | every job in this client's state directory (unfinished or finished in the last 24 hours), or pass a group id for its local group view (`needs_lead`, `last_error`) |
| `list_attempts` | autobahn | a task's worker runs, their attempt ids and base commits, and their reviews |
| `list_groups` | autobahn | attempt groups for this project, newest inserted first (by row id), with their slots |
| `get_group` | autobahn | one attempt group's slots, attempts (ids, branches, outcomes, verdicts, `sibling_refs`) and selection status |
| `project_brief` | autobahn | open tasks by state, recent activity and the doc index |
| `search_tasks` | autobahn | tasks in `review` or `in_progress`, `blocked` tasks labelled `experiment`, and open tasks labelled `needs-owner` |
| `list_handoffs` | autobahn | a parked experiment task's latest handoff, for its park lines |
| `whoami` | autobahn | your own actor, to tell your leases from workers' |
| `get_task` | autobahn | a task's state, latest handoff and history |
| `update_task` | autobahn | convert a needs-owner task: remove or re-add the label |
| `checkpoint` | autobahn-client | only to release a task this session holds with uncommitted work |
| `list_docs` | autobahn | find an earlier lead handoff |
| `read_doc` | autobahn | read it, and its version |
| `write_doc` | autobahn | write the lead handoff |
| `record_lead_usage` | autobahn-client | record this session's token usage for the project, up to now |
| `renew_lead` | autobahn | keep the lead lease while suspending; a refusal means it is lost |
| `release_lead` | autobahn | release the lead lease, the last step |
| `ask_owner` | autobahn | unattended: the one "Ready to merge" owner question |
| `withdraw_question` | autobahn | unattended: withdraw an earlier suspend's open merge question |

`search_tasks` and `project_brief` return a brief by default (ref, title,
state, priority, assignee, lease holder and a 200-character body excerpt),
and `job_status` with no job id lists jobs without handoff bodies. Call
`get_task` or `job_status` with the job id for what the handoff doc must
quote. `write_doc` returns the doc's path and version, not its body.

Unattended (`AUTOBAHN_LEAD_UNATTENDED=1`), the rules in the `lead-resume`
skill's `references/unattended.md` apply here too: no AskUserQuestion, and
nothing on its may-not list.

## 1. Stop starting things

From the moment the person asks to suspend, or the session decides to:

- Do not call `dispatch`, `pickup`, `select_attempt`, `add_group_jobs` or
  `abandon_group`, and do not merge, tag or release. Call `checkpoint` only as
  step 2 item 6 allows.
- Do not wait on jobs (`wait_job`). A running job keeps running (and for an
  open attempt group, a running client or service dispatches subsequent
  planned slots on its `[resume]` interval) and the next lead reviews it.
- Finish only the step in hand if stopping halfway would leave a mess, such
  as a half-recorded review. Say in the doc which steps you finished.
- **Lease lost.** If a `renew_lead` was refused (another session forced
  the lead lease over, or it expired), suspend at once: do not finish the
  step in hand; record in the doc what was half done, and go on with steps
  2 to 6. Step 5's `release_lead` is then refused; that is expected.
- A background agent or task watching jobs for you ends with the session.
  List the jobs it watched under "Jobs running" so the next lead watches
  them.
- To stop a process you started, such as a test run, kill it by its process
  id. Do not use `pkill -f` or `killall`: a pattern or a program name can
  match other jobs' workers on this machine (AB-2359).

## 2. Collect the state

1. `job_status` with no job id. It lists the jobs in this client's state
   directory, including other projects' and other sessions' jobs. A client
   started with a different `AUTOBAHN_STATE_DIR` has its own list; say in
   the doc which state directory you read if more than one is in use.
   Keep the jobs whose task ref is `<KEY>-<number>` for this project's key
   (`AB-12` for project `AB`, not `ABC-12`). Note the others in one line
   each so the next lead leaves them alone.
2. For each of this project's jobs, record: job id, task, worker, model,
   phase, the attempt id (empty while the job runs; the next lead reads it
   from `job_status` or `list_attempts` once the job uploads it), and
   `base_commit`. A finished job goes under "Done this session" only once
   its verdict has been carried out: merged and completed, sent back with
   `checkpoint`, or re-dispatched. Otherwise it goes under "Finished, not
   reviewed", or under "Reviews in progress" with the verdict recorded and
   not yet acted on.
3. `search_tasks` with `states: ["review", "in_progress"]` for the
   project. A task in `review` with no job above was dispatched from
   another machine or state directory, or finished more than 24 hours ago;
   get its attempt and base commit from `list_attempts`.
4. Attempt groups: call `list_groups` with `project: "<KEY>"` (returned
   newest inserted first, by row id). For every group that is `open` or
   `abandoning`, and every `finished` (or `abandoned`-with-attempt) group on
   an open task whose selection is not yet recorded (`selected: false`) or
   whose chosen attempt is not yet merged and completed, call `get_group`
   with the group id, plus `job_status` with the group id for local state
   (`needs_lead`, `last_error`, `warnings`). Record:
   - the group id, task ref, state (`open`, `abandoning`, `finished`,
     `abandoned`), `base_commit`, and any `needs_lead`, `last_error` or
     `abandon_reason`;
   - each slot: slot index, worker, slot state (`planned`, `claimed`,
     `ended`, `canceled`, `replaced`), `job_id`, `attempt` id, `code.branch`
     (`task/<ref>-<group id>-<job id>`, lowercase `<ref>`), outcome, newest
     review verdict (or `unreviewed`), and any non-`server` `sibling_refs`
     findings;
   - selection status: `none` yet, or `chosen` attempt id (or `null`),
     ranking tiers, and whether the chosen branch is merged and completed;
   - which worker ran in slot 0 of the latest group (when comparing workers
     across tasks), so the next lead alternates worker order on the next
     group dispatch.
5. Parked experiment tasks: `search_tasks` with `states: ["blocked"]` and
   `label: "experiment"`, then the latest handoff of each (`list_handoffs`
   with `limit: 1`). One whose handoff has `autobahn-park: systemslab <id>`
   lines is waiting on the lab; a running autobahn-client dispatches it
   when the experiments finish if the project is in client.toml's
   `[resume.projects]`, and otherwise the next lead does (the `experiment`
   skill, "Reviewing a parked attempt"). List each with its experiment ids, the
   parked attempt, and whether its method review at park time is recorded.
6. Tasks this session holds: the tasks this session called `pickup` on.
   Confirm each with `get_task`: keep it if `lease_holder` is your own
   actor (`whoami`) and no job from item 1 is running on it. Do not use
   `search_tasks` with `mine: true` for this; it also returns tasks held
   by dispatched workers, which run as other actors of the same user.
   Another session under your token is the same actor as you, so
   `lease_holder` alone does not separate its leases from yours; start
   from your own pickups. For each, record why it is held (a review in
   progress, work in a checkout) and the checkout's path. If the checkout
   has uncommitted work, `checkpoint` with `release` for that task, with a
   handoff that says what the work is; that is the one `checkpoint` this
   skill allows. Otherwise leave the lease; it expires 30 minutes after
   the last progress and the task returns to the state it was claimed
   from.
7. For each job or task, write what to check in review: the claims in the
   worker's handoff you doubt, the acceptance criteria that are hard to
   verify, a file another job also touches.
8. Reviews in progress: the PR, the head commit the review ran on, each
   finding and whether it is answered, whether `review_attempt` has
   been recorded, and the reviewer subagent's agent id, so the next lead
   passes it as `reviewer_agent_id` if it records the review.
9. Decisions made in the session and not yet filed as tasks or written
   anywhere else. File nothing new now; list them.
10. The next dispatches, in order, each with the worker (or, for an attempt
    group, the `workers` list in the order to dispatch — alternating from the
    previous group — and any `samples`, `base` or `handoff`) that the
    dispatch policy gives it, and the reason for the order (a task it waits
    on, files it shares with a running job).
11. Questions that are the person's to decide and are still open.
12. Tasks labelled `needs-owner`: `search_tasks` with
    `label: "needs-owner"` and no `states` (it then returns only open
    tasks). A lead never leaves `needs-owner` on a task without a question
    record. When nobody watches the session, an owner decision is asked
    with `ask_owner`, which adds the label itself; adding the label for a
    question that was never asked is forbidden. A needs-owner task with no
    question record is converted on sight: a decision becomes an
    `ask_owner` question with options and a recommendation; a task waiting
    only on the owner's own action, or a dated reminder, loses the label
    (the task body keeps the action). The one labelled state without an
    open question: an answered question was applied and the remaining step
    is the owner's own — then `apply_answer` with a note whose first line
    states that step, and re-add the label (`update_task`); the web inbox
    shows the line as a "Waiting on you" to-do. For each task still
    labelled, record its state, and the question as the owner should read
    it, with its options and the lead's recommendation (`get_task`). A
    blocked one is listed too, so it is not lost, but the next lead does
    not ask about it until it is unblocked. The label stays while its
    question is open; do not remove it to tidy up. `get_task` lists the
    task's owner questions: give each one's id and state (`open`, or
    `answered` and not yet applied, with the answer).
13. Unattended, PRs reviewed and accepted but not merged because the
    project's `allow_merge` is false: list each (task, PR, attempt, head,
    CI) for "Ready to merge", and ask the owner about them in one question
    with `ask_owner`, on the task of the oldest PR: "Merge these N PRs?",
    the PRs in `context`, options `all` and `none`, recommendation `all`;
    the owner names a subset with "other". Ask once per suspend: if an
    earlier suspend's merge question is still open, `withdraw_question` it
    (you asked it) before asking the new one; if the withdrawal is refused
    because a different actor asked it, leave it open, skip the new
    question and name the old one's id instead. Put the question id in the
    doc.

## 3. Write the doc

Path `handoffs/lead-<YYYY-MM-DD>` and title `Lead handoff <YYYY-MM-DD>`, in
the project, dated today in UTC.

- `list_docs` for the project first. If today's doc exists (an earlier
  suspend today), `read_doc` it and pass its version as `base_version`;
  the earlier version stays in the doc's history. Otherwise pass
  `base_version: 0`.
- If an earlier lead handoff exists, read the newest one. Carry forward
  everything in it that is still true and not done: its "How the lead
  works here" section, its open questions (and its "Tasks labelled
  needs-owner" rows whose task still carries the label), dispatches not
  yet made. The
  next lead reads only the new doc.

Write it for a lead with none of your context. Use these sections, and
write "None." under any that is empty rather than dropping it:

```markdown
# Lead handoff <YYYY-MM-DD>

From <agent, model> to the next lead session. As of <YYYY-MM-DD HH:MM>Z.

## Jobs running
| Job | Task | Worker | Attempt | Base | Check in review |

## Finished, not reviewed
| Job | Task | Worker | Attempt | Base | End | Check in review |

## Attempt groups
For each open, abandoning, unselected, or selected-unmerged group:
- Group `<id>` on TASK (`<state>`, base `<sha>`, selection: none | chosen `<attempt>` / `null`, `needs_lead` / `last_error` if any; latest slot-0 worker for alternating order):
  | Slot | Worker | Slot state | Job | Attempt | Branch | Outcome | Review verdict | Notes / sibling_refs |

## Parked experiment tasks
| Task | Experiment ids | Parked attempt | Method review at park |

## Tasks this session holds
Task, why it is held, checkout path, whether it was released with a
checkpoint.

## Reviews in progress
For each: task, PR, reviewed head, findings so far and which are answered,
whether review_attempt is recorded.

## Other projects' jobs on this machine
Job, task, worker. Leave them alone.

## Ready to merge
Unattended with allow_merge false; with the owner question's id.
| Task | PR | Attempt | Head | CI |

## Done this session
Merged PRs with their merge commits, releases and tags, tasks filed,
reviews recorded (task and attempt id), attempt-group selections recorded
(group id and chosen attempt).

## Decided, not filed

## Backlog, gated
From the grooming pass (lead-resume, "Groom the backlog"): each `backlog`
task checked and left parked, with its gate named, or "undecided" with its
question id or "not asked". Carry the previous doc's rows forward while the
task is still gated or undecided.
| Task | Gate | Checked |

## Ready-aged
Unattended, in a project with `ready_aged = true` (lead-resume's
`references/unattended.md`, "Ready-aged tasks"): each `ready_aged` task,
with what this session did (dispatched, asked, moved to `backlog`) and why.
| Task | Done | Why |

## Next dispatches, in order
1. TASK to worker (or group `workers` in alternating order): why it is next;
   what it waits on. Include each task the grooming pass promoted to
   `ready`, with a worker suggestion.

## How the lead works here
Project practice: how reviews are run and recorded (`review_tier` on each
attempt, the review at its `use_tier` with that tier's brief, or at T2 if
`review_tier` fails, and the tier recorded with `review_attempt`'s `tier`;
whether client.toml's `[review] tiers` is on), attempt-group rules (alternate
worker order between groups, review each attempt from its branch without
`pickup`, never merge any group attempt before `select_attempt`, rank all
accepted attempts when three or more are accepted), merge rules, release
steps, what must not appear in the repository, inference servers. Carried
from the previous handoff and corrected.

## Tasks labelled needs-owner
| Task | State | Question | Options | Recommendation |

## Questions for the person
Each stated in full, with the options. Questions on a task labelled
needs-owner go in the section above, not here.
```

Cite a job id, attempt id, commit or PR for each claim. Do not put secrets,
tokens or anything the project's rules keep out of the tracker in the doc.

## 4. Record the session's usage

Call `record_lead_usage` with the project key, after the doc is written so
the usage includes writing it. It sends this session's token usage since
the last recording (counts only, no message text) as a project-level row,
with that of its subagents (reviewers, watchers, searches) except what a
review recorded with `reviewer_agent_id` already counts;
calling it twice does not count anything twice. If it fails, give the
error in step 6 and do not retry it in a loop. It can be recorded later
from this machine by calling `record_lead_usage` with this session's id as
`session_id`; give the id in step 6.

Under pi, pass `session_id` on the call: run `echo $PI_SESSION_ID` with the
shell tool and use the result. pi does not give its MCP servers the session
id, so a call without it fails.

In Claude Code, a call with no `session_id` records the session whose
transcript holds the call, found by the tool-use id Claude Code sends with it, so it follows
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

## 5. Release the lead lease

Last, after the doc and `record_lead_usage`: call `release_lead` with the
project, the session id `lead-resume` step 0 claimed with
(`AUTOBAHN_LEAD_SESSION` when set), the scope if it claimed one,
`handoff_path` (the doc's path, `handoffs/lead-<YYYY-MM-DD>`) and
`handoff_version` (the version `write_doc` returned). A refusal as not held
means the lease was lost or never claimed; say so in step 6. Do not claim
it again to release it. A server with no `release_lead` has no lease to
release; skip this step.

Releasing before the doc is written is an error, and dispatched jobs still
running are no reason to: they are what the doc's "Jobs running" section
is for. Everything only the doc carries — those jobs and what to check in
their reviews, tasks the session holds, answers not yet applied — dies
with the session otherwise. Unattended, the client refuses to exit such a
session (AB-3818): it looks for a `handoffs/lead-*` doc version written
during the session, types "Suspend now with the lead-suspend skill."
instead of `/exit` when there is none, and kills the session
`suspend_grace_minutes` after the nudge, counted as a death. If you
released first by mistake, still write the doc and call
`record_lead_usage`: the client exits on the doc itself, and classifies
the session by it.

## 6. Tell the person

Give the doc's title and path, the number of jobs still running, and the
first item in Next dispatches. Name `lead-resume` as the skill for the next
session.

Unattended, nobody reads this but the session log; say it in two lines,
then end your turn. The agent cannot run `/exit` itself; the client exits
the CLI (`/exit`) once it sees the lease released and the session idle.
