---
name: delegate
description: Hand an autobahn task to a headless worker on this machine and review what it returns before the task is completed — check the task suits a worker, make its body self-sufficient, dispatch it, wait for the job, then check every claim in the worker's handoff against the diff and the tests and record the verdict with review_attempt. Use when an autobahn task in hand is small and specified, its acceptance criteria name a test command, and the user has not asked for it to be done in the session; when asked to delegate or dispatch an autobahn task to another agent or a local model; when a dispatched job finishes; and when asked to review a worker's attempt. Not for a headless worker whose prompt tells it to write its handoff to .autobahn-handoff.md.
---

# delegate

autobahn-client can start a headless worker (Claude Code, Codex, pi or a
local model) on a task. The worker runs in its own git worktree on this
machine, commits, and writes a handoff; the client pushes its commit and
records the handoff when it exits. You then review that work before the
task is completed. Picking a task up, checkpointing and the handoff format
are in the `autobahn` skill.

If your prompt tells you to write your handoff to `.autobahn-handoff.md`,
you are a headless worker started by `dispatch`. Do not follow this skill;
follow the instructions in your prompt.

| Tool | Server | Use |
| --- | --- | --- |
| `list_workers` | autobahn-client | headless workers on this machine and what each is good at |
| `dispatch` | autobahn-client | start a headless worker on a task |
| `wait_job` | autobahn-client | wait for a dispatched job, up to 10 minutes per call |
| `job_status` | autobahn-client | a job's state without waiting |
| `cancel_job` | autobahn-client | stop a job |
| `pickup` | autobahn-client | claim a task and check out its latest handoff's commit |
| `checkpoint` | autobahn-client | commit, push and record a handoff; with `release`, stop working on the task |
| `update_task` | autobahn | edit a task's body or acceptance criteria |
| `list_attempts` | autobahn | a task's worker runs and their reviews |
| `review_attempt` | autobahn | record your verdict on a worker's run, claim by claim |
| `complete_task` | autobahn | finish a task |

The client's `dispatch`, `pickup` and `checkpoint` act on the repository
given as `repo_path`, else on the directory the client was started in.
Changing directory in your shell does not change which repository they
use; pass `repo_path` when the task's repository is not the one the client
started in.

Do not call `claim_task`, `release_task` or `write_handoff` on the server
directly for a task whose work is in a git repository; `pickup` and
`checkpoint` call them after the git step succeeds.

## 1. Dispatch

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
4. `dispatch` (with `repo_path` if needed), then `wait_job` until the job
   is no longer running. Claude Code moves a tool call that runs longer
   than 120 seconds to the background and reports its result later; pass a
   `timeout_seconds` under 120 and call `wait_job` again to keep waiting in
   the foreground. A job runs in its own supervisor process and keeps
   running when this client exits; after a restart, `job_status` lists it
   and `wait_job` waits on it. If its supervisor died, the first client
   that looks at the job kills what is left of it and releases the task:
   into its prior state, with no handoff, if the supervisor died before the
   worker stage; otherwise with a handoff naming the kept worktree, to
   `review` or `blocked` if it was dispatched from that state, else to
   `ready` (a job whose `finish` had already returned goes to `ready`).
5. A job that succeeded leaves the task in `review` with the worker's
   handoff and pushed commit. A job whose `end` is `failed`, `timed_out` or
   `canceled` after its worker started leaves it in `ready`, with a
   handoff that says what happened; if the push also failed, there is no
   commit, and the handoff names the worktree on this machine that holds
   the work. A job whose `end` is `terminated` (a signal to its
   supervisor) or `supervisor_lost` leaves it in `review` or `blocked` if
   it was dispatched from that state, else in `ready`, with such a
   handoff. A job canceled or failed before its worker started
   (`start_failed`) returns the task to the state it was in, with no
   handoff.

## 2. Review the result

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
   - `prompt_template` and `prompt_template_version`: for
     reviewer comparison by (model, prompt). If your review brief comes
     from a fixed file committed in a git repository, `prompt_template`
     is the skill's name as listed (for example `cs:review`) and
     `prompt_template_version` is the 64-character hash printed by
     `(cd "$(git rev-parse --show-toplevel)" && git cat-file -e HEAD:<path> && git diff --quiet HEAD -- <path> && git show HEAD:<path> | shasum -a 256 | cut -d' ' -f1)`,
     run anywhere in the repository with `<path>` relative to its root
     (`sha256sum` in place of `shasum -a 256` prints the same hash). If
     it prints no hash, the file is missing, uncommitted or modified:
     omit both. Omit both too when the brief is not a fixed file. Do not
     send empty strings.
   - `attempt`: the job's `attempt` id, from `wait_job` or `job_status`.
     If the job has none and its warning says the attempt was kept, it is
     uploaded when the client next starts and then appears in
     `list_attempts`; otherwise the run cannot be reviewed. Do not review
     another attempt in its place.
5. If it passes, `complete_task` with a summary that says what you checked.
   If not, `checkpoint` with `release` and a handoff (the format in the
   `autobahn` skill) whose Left to do lists each finding, then dispatch
   again or leave it for someone else.
