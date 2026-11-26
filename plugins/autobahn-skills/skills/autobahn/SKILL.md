---
name: autobahn
description: Work on a task tracked in autobahn so another person or agent can continue it — pick the task up (claim it and check out the code its last handoff points at), read the handoff before doing anything, checkpoint (commit, push and write a handoff) at milestones and before stopping, write handoffs for a reader with none of your context, hand well-specified tasks to headless workers and review what they return before completing the task. Use when asked to pick up, resume, continue or start an autobahn task (references like WEB-12), when ending a session or running low on context with work in progress, when asked to hand off, checkpoint or write a handoff, when asked to delegate or dispatch a task to another agent or a local model, and when a dispatched job finishes.
---

# autobahn

autobahn tracks tasks for a team of people and agents. A task moves between
workers through handoffs: the outgoing worker pushes its code and writes a
summary; the next worker, possibly a different agent on a different
machine, reads that summary and the pushed commit and carries on. The
summary is the only context the next worker gets. This skill is the
procedure for picking work up, saving it, handing it off, and delegating it.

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
| `project_brief` | autobahn | orientation: open tasks, recent activity, doc index |
| `search_tasks` | autobahn | find a task |
| `get_task` | autobahn | a task, its latest handoff and its history |
| `list_handoffs` | autobahn | earlier handoffs, newest first |
| `list_attempts` | autobahn | a task's worker runs and their reviews |
| `review_attempt` | autobahn | record your verdict on a worker's run, claim by claim |
| `log_progress` | autobahn | a note on the task; extends your lease |
| `complete_task` | autobahn | finish a task |
| `create_task` | autobahn | add a task |
| `update_task` | autobahn | edit a task's body or acceptance criteria |
| `search_knowledge` | autobahn | search project docs |
| `write_doc` | autobahn | record something the next person needs beyond this task |

Do not call `claim_task`, `release_task` or `write_handoff` on the server
directly for a task with code. The client's `pickup` and `checkpoint` call
them for you after the git step succeeds.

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
   - `checkout_skipped` unset: the latest handoff has no commit (no
     handoff yet, or a worker whose push failed; its handoff says where its
     worktree is).

With no handoff, `pickup` checks nothing out and leaves the repository on
whatever branch it was, which may be another task's. Switch to the remote's
default branch, up to date, and create a branch for the task before
changing anything; `checkpoint` refuses `main` and `master`.

The lease lasts 30 minutes by default (`pickup` takes `lease_minutes`, up
to 480) and `log_progress` extends it.

## 2. Checkpoint

Call `checkpoint` with a handoff body when you reach a milestone, before a
risky change, and before your context runs low. It commits the working
tree, pushes, and records the handoff against the pushed commit. Untracked
files are an error unless you pass `include_untracked`; add them to
`.gitignore` or pass it, deliberately.

To stop working on a task without finishing it, call `checkpoint` with
`release` set. Use `release_state` `blocked` if it cannot proceed without
someone else, else leave the default, `ready`.

If `checkpoint` fails after the push, the error says so; check
`list_handoffs` before calling it again. Handoff bodies are limited to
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

## 4. Delegate

A headless worker suits a task that is well specified and checkable: the
body says what to change and the acceptance criteria name a command that
passes. It does not suit a task that needs judgement the task body does not
supply.

1. `list_workers`. Pick one whose `notes` fit the task. A worker with
   `dispatchable` false cannot run headless (interactive-only, or it would
   bill per token); do not try to work around that.
2. If the task body would not let a stranger start, improve it with
   `update_task` first. The worker sees the task's title, body and
   acceptance criteria, the latest handoff, and the code; nothing else.
3. The task must not be leased, including by you. If you picked it up,
   `checkpoint` with `release` first.
4. `dispatch`, then `wait_job` until the job is no longer running. Claude
   Code moves a tool call that runs longer than 120 seconds to the
   background and reports its result later; pass a `timeout_seconds`
   under 120 and call `wait_job` again to keep waiting in the foreground. Jobs
   exist only inside this client process: if the client restarts, the job
   is gone, its worker is killed, and the task returns to `ready` when the
   lease expires.
5. A job that succeeded leaves the task in `review` with the worker's
   handoff and pushed commit. A job that failed, timed out or was canceled
   leaves it in `ready`, with a handoff that says what happened; if the
   push also failed, there is no commit, and the handoff names the worktree
   on this machine that holds the work.

## 5. Review a worker's result

Do not complete a task on the worker's word.

1. `pickup` the task to check out the worker's commit.
2. Read the diff from the commit the worker started from: the job's `base`
   (from `wait_job` or `job_status`), or the previous handoff's commit.
   Check every Done item in the worker's handoff against the diff; small
   models in particular claim work they did not do.
3. Run the commands under How to verify, and the acceptance criteria.
4. Record the review with `review_attempt`, before step 5. It is the
   label that decides whether the run becomes training data, so be exact:
   - `verdict`: `accept` if the work meets the acceptance criteria, else
     `reject` with one `findings` entry per problem.
   - `claims`: every Done and Decisions claim in the worker's handoff, one
     entry each, `supported` true or false, and `evidence` (a file and
     line, or a command and its output). Accepted code with a false claim
     is still `accept`, with that claim marked unsupported.
   - `corrected_handoff`, when any claim is unsupported: the worker's
     handoff with every false claim removed or fixed, otherwise unchanged.
     If another model wrote it, set `corrected_by` to that model.
   - `agent`: your agent and model. The model is required: exports use it
     to leave out a model's claim checks and corrections.
   - `attempt`: the job's `attempt` id, from `wait_job` or `job_status`.
     If the job has none (its upload failed, with a warning saying so), the
     run cannot be reviewed; do not review another attempt in its place.
5. If it passes, `complete_task` with a summary that says what you checked.
   If not, `checkpoint` with `release` and a handoff whose Left to do lists
   each finding, then dispatch again or leave it for someone else.
