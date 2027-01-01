---
name: autobahn
description: Work on a task tracked in autobahn so another person or agent can continue it — pick the task up (claim it and check out the code its last handoff points at), read the handoff before doing anything, checkpoint (commit, push and write a handoff) at milestones and before stopping, and write handoffs for a reader with none of your context. Use when asked to pick up, resume, continue or start an autobahn task (references like WEB-12), when ending a session or running low on context with work in progress on one, and when asked to hand off, checkpoint or write a handoff. Not for a headless worker whose prompt tells it to write its handoff to .autobahn-handoff.md; for dispatching a task or reviewing a worker's result, use the delegate skill; for handing a lead session across tasks to the next one, use lead-suspend or lead-resume.
---

# autobahn

autobahn tracks tasks for a team of people and agents. A task moves between
workers through handoffs: the outgoing worker pushes its code and writes a
summary; the next worker, possibly a different agent on a different
machine, reads that summary and the pushed commit and carries on. The
summary is the only context the next worker gets. This skill is the
procedure for picking work up, saving it and handing it off. Dispatching a
task to a headless worker, and reviewing what the worker returns, are in the
`delegate` skill.

If your prompt tells you to write your handoff to `.autobahn-handoff.md`,
you are a headless worker started by `dispatch`. Do not follow this skill:
the process that dispatched you holds the task's lease and records your
handoff. Follow the instructions in your prompt.

## The two servers

| Server | Runs | What it is for |
| --- | --- | --- |
| `autobahn` | shared, remote | tasks, leases, handoffs, docs, history |
| `autobahn-client` | on this machine | anything that touches git or starts a worker |

Use the client's tool whenever one exists for what you are doing. It does
the git half and the tracker half in one call, so a handoff is never
recorded for a commit that was not pushed.

| Tool | Server | Use |
| --- | --- | --- |
| `pickup` | autobahn-client | claim a task and check out its latest handoff's commit |
| `checkpoint` | autobahn-client | commit, push and record a handoff; with `release`, stop working on the task |
| `list_workers` | autobahn-client | headless workers on this machine and what each is good at |
| `dispatch` | autobahn-client | start a headless worker on a task |
| `wait_job` | autobahn-client | wait for a dispatched job, up to 10 minutes per call |
| `job_status` | autobahn-client | a job's state without waiting |
| `cancel_job` | autobahn-client | stop a job |
| `extend_job` | autobahn-client | keep a running job's worker from being stopped for some more minutes, up to its cap |
| `project_brief` | autobahn | orientation: open tasks, recent activity, doc index |
| `search_tasks` | autobahn | find a task |
| `get_task` | autobahn | a task, its latest handoff and its history |
| `list_handoffs` | autobahn | earlier handoffs, newest first |
| `list_attempts` | autobahn | a task's worker runs and their reviews |
| `review_tier` | autobahn-client | how deep to review a worker's run (T0, T1, T2), from its diff |
| `review_attempt` | autobahn-client | record your verdict on a worker's run, claim by claim, with the reviewer subagent's usage since its last review |
| `select_attempt` | autobahn-client | record which attempt of an attempt group goes forward, with its ranking and reason |
| `subagent_usage` | autobahn-client | a subagent's cumulative token usage; not for recording a review |
| `record_lead_usage` | autobahn-client | record a lead session's token usage for its project; see the `lead-resume` and `lead-suspend` skills |
| `log_progress` | autobahn | a note on the task; extends your lease |
| `complete` | autobahn-client | finish a task whose work is in a git repository, then delete its merged `task/<ref>` branches |
| `complete_task` | autobahn | finish a task with no git repository |
| `create_task` | autobahn | add a task |
| `update_task` | autobahn | edit a task's body or acceptance criteria |
| `search_knowledge` | autobahn | search docs, each task's latest handoff, review findings and synced `docs/journal` entries |
| `read_doc` | autobahn | read a project doc, such as the `research/<ref>-<slug>` doc a task cites |
| `search_papers` | autobahn | search the researcher's arXiv corpus by title and abstract |
| `get_paper` | autobahn | a paper's full text, in parts |
| `write_doc` | autobahn | record something the next person needs beyond this task |

`list_workers`, `dispatch`, `wait_job`, `job_status`, `cancel_job`,
`extend_job`, `list_attempts`, `review_tier`, `review_attempt` and `subagent_usage` are for delegating; see the `delegate`
skill. Record a review with the client's `review_attempt`, not the
server's: the client's reads the reviewer's usage from its transcript.

Do not call `claim_task`, `release_task` or `write_handoff` on the server
directly for a task whose work is in a git repository. The client's
`pickup` and `checkpoint` call them for you after the git step succeeds.

When the person in your session has you file a release task, move one to
`ready` or name its version, finish with a `log_progress` note on it that
says which of these you did: "Attended: <person> asked for release
<version>; filed, moved to ready, version named". An unattended lead with
`allow_release` releases without a question only a task whose history shows
this. Never write the note as a worker or in an unattended session.

Write tools return identifiers and state, not what you sent.
`checkpoint` returns the pushed `code`, the handoff's `id` and, with
`release`, the task's state and lease. `complete`, `complete_task`,
`create_task` and `update_task` return the task's ref, state, priority and
lease. `review_attempt` returns the review id, the verdict and the number
of findings and claims. To read a body, a handoff or findings back, use
`get_task`, `list_handoffs` or `list_attempts`.

Read tools take `detail`. `search_tasks` and `project_brief` return
`brief` by default (a 200-character body excerpt, no acceptance); pass
`detail: "full"` for whole tasks. `get_task` returns `full` by default;
`detail: "brief"` gives the newest 10 history events and the count per
kind. `job_status` with a job id returns `full`, the handoff included; with
no job id it returns `brief` and leaves handoff bodies out. `pickup`
returns the full latest handoff either way.

The client's git tools act on the repository given as `repo_path`, else on
the directory the client was started in. Changing directory in your shell
does not change which repository they use; pass `repo_path` when the
task's repository is not the one the client started in.

## 1. Pick up

1. Find the task: `search_tasks`, or `project_brief` for the project.
2. Call `pickup` with your model and session id, and `repo_path` if the
   task's repository is not the client's starting directory.
3. Read `latest_handoff` in full before anything else. Read it as a claim
   to check, not as fact: confirm what it says is done against the code
   (`git log` and `git diff` from the previous handoff's commit) before
   building on it.
4. Check `checked_out`. If it is null, the repository was not moved:
   - `checkout_skipped` set: it says why (uncommitted changes, no matching
     remote, a diverged local branch, a commit not on the remote, a branch
     held by a failed job's worktree). Fix that before working, or you will
     build on the wrong commit.

When the latest handoff has no commit (no handoff yet, or a worker whose
push failed; its handoff says where its worktree is), `pickup` puts the
repository on the task branch, `task/<ref in lowercase>`, and
`task_branch` says how: an existing local branch, the remote's branch of
that name, or a new branch at the tip of the remote's default branch. Work
there; `checkpoint` pushes it. If `pickup` could not move the repository
(uncommitted changes, an untracked file the branch would overwrite, no
remote pointing at the project's repository, or, with no URL recorded, no
remote to use), `checkout_skipped` says why.
A project with no repository URL recorded is not checked: pass
`repo_path` for the right clone. If you were already on the task
branch, it stays there with your changes.

`checkpoint` refuses, with nothing committed or pushed, when you do not
hold the task: the task is done, canceled or unknown, someone else holds
its lease, or no one does and you were not the last to claim it. Call
`pickup` first.

`pickup` refuses a task whose live lease another session of your own actor
holds (its `lease_session_id` is not your session id), naming that session
and its latest progress note: two sessions under one actor token look the
same to the server. Leave the task to that session. Pass `take_over: true`
to claim it anyway only when that session has stopped, or is this one from
before a /clear; the takeover is recorded as a progress note.

The lease lasts 30 minutes by default (`pickup` takes `lease_minutes`, up
to 480) and `log_progress` extends it.

### A task that comes from research

If the task body, or a doc it links, cites a research doc
(`research/<ref>-<slug>`) or an arXiv id, start from the research, not
from the title. Before designing anything:

1. `read_doc` each research doc it cites. Its "What to try" section, with
   the measurement that would show the change works, is the design's
   starting point.
2. `search_knowledge` with the paper's mechanism terms (the technique, the
   data structure, the measurement), not the task title, to find sibling
   research docs and journal entries on the same idea.
3. `search_papers` with the same terms for sibling papers, and `get_paper`
   for the cited paper's full text when the doc's summary is not enough.

You may disagree with the doc: its numbers may not transfer, or a sibling
doc or journal entry may rule the idea out. Then say in the handoff's
Decisions what you did instead and why, citing what you read.

## 2. Checkpoint

Call `checkpoint` with a handoff body when you reach a milestone, before a
risky change, and before your context runs low. It commits the working
tree, pushes, and records the handoff against the pushed commit. Untracked
files are an error unless you pass `include_untracked`; add them to
`.gitignore` or pass it, deliberately.

To stop working on a task without finishing it, call `checkpoint` with
`release` set. Use `release_state` `blocked` if it cannot proceed without
someone else, else leave the default, `ready`.

If `checkpoint` fails after the push, the error says so. Call it again
with the same body: it records the handoff only if the server does not
have it. Handoff bodies are limited to
64 KiB; put longer material in a doc with `write_doc` and link it.

## 3. Write the handoff

The reader has none of your context and may be a different model. Write the
body as markdown with these sections, in this order:

| Section | What goes in it |
| --- | --- |
| Goal | what the task is for, in one or two sentences |
| Done | what you did in this session, each item checkable in the code |
| Decisions | choices you made and why, so they are not reopened |
| Ruled out | approaches you tried or rejected, and why; the next worker would otherwise try them again |
| Left to do | the next concrete steps, in order |
| Open questions | what you could not decide, and who can |
| How to verify | the exact commands, and what passing looks like |

Rules:

- Done lists your work only. Do not copy the previous handoff's Done; the
  history keeps it. Before checkpointing, check each Done item against
  `git diff` from the commit you picked up.
- Name files, functions, commands and error messages. "Fixed the parser"
  tells the next worker nothing they can check.
- State uncertainty directly: "I don't know whether X".
- No secrets. Every member of the customer can read a handoff.

## Finish

When the work is merged, call the client's `complete` with a summary, not
the server's `complete_task`, for a task whose work is in a git repository.
It calls `complete_task`, then deletes `task/<ref>` on the remote when its
changes are in the remote's default branch, local `task/<ref>` and
`task/<ref>-*` branches whose commits are on the remote or in the default
branch, and job worktrees with no uncommitted or untracked files. A branch it keeps is named, with its
tip, in `git.warnings`; read them. Open the pull request from `task/<ref>`
itself, not a new branch, so GitHub's delete-on-merge removes the remote
branch. Use `complete_task` for a task with no git repository.
