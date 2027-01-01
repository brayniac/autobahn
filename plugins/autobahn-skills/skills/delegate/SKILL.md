---
name: delegate
description: Hand an autobahn task to a headless worker (or an attempt group of workers) on this machine and review what it returns before the task is completed — check the task suits a worker, make its body self-sufficient, dispatch it (or a group with workers/samples), wait for the job or group, check every claim in each worker's handoff against the diff and the tests, record each verdict with review_attempt, and for a group choose the winner with select_attempt before merging. Use when an autobahn task in hand is small and specified, its acceptance criteria name a test command, and the user has not asked for it to be done in the session; when comparing workers on one task with an attempt group; when asked to delegate or dispatch an autobahn task to another agent or a local model; when a dispatched job or group finishes; and when asked to review a worker's attempt. Not for a headless worker whose prompt tells it to write its handoff to .autobahn-handoff.md.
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
| `dispatch` | autobahn-client | start a headless worker on a task, or an attempt group (`workers`/`samples`), or advance/extend a group (`group`, `workers`, `replaces`) |
| `wait_job` | autobahn-client | wait for a dispatched job or attempt group, up to 10 minutes per call |
| `job_status` | autobahn-client | a job's or attempt group's state without waiting |
| `cancel_job` | autobahn-client | stop a job, or pass a group id to abandon the group and stop its running job |
| `extend_job` | autobahn-client | keep a running job's worker from being stopped for some more minutes, up to its cap |
| `pickup` | autobahn-client | claim a task and check out its latest handoff's commit (do not use to review attempt-group branches) |
| `checkpoint` | autobahn-client | commit, push and record a handoff; with `release`, stop working on the task |
| `update_task` | autobahn | edit a task's body or acceptance criteria; drop a label (`labels` replaces the whole list: pass the others) |
| `list_attempts` | autobahn | a task's worker runs and their reviews |
| `list_groups` | autobahn | attempt groups, newest inserted first (by row id), optionally filtered by `project`, `task` or `state` |
| `get_group` | autobahn | one attempt group: `group` (`base_commit`, `repo`, `state`, `slots`), `attempts` (`code`, `slot`, `started_at`, `sibling_refs`, `default_branch_commit`, newest `verdict`), and newest `selection` |
| `add_group_jobs` | autobahn | add planned slots to an open or unselected finished group, or re-run a job with `replaces` (requires a caller `request` id; prefer `dispatch` with `group` and `workers`, which tracks `request` and starts the next slot) |
| `abandon_group` | autobahn | abandon an open or unselected finished group with a `reason`; `cancel_job` with a group id calls it and also stops a running job on this machine |
| `review_tier` | autobahn-client | how deep to review an attempt: T0, T1 or T2 from its diff and the task's reviews |
| `review_attempt` | autobahn-client | record your verdict on a worker's run, claim by claim, with the reviewer subagent's usage since its last review |
| `select_attempt` | autobahn-client | record which attempt of a finished or abandoned attempt group goes forward, with its `ranking` and `reason` |
| `subagent_usage` | autobahn-client | a subagent's cumulative token usage; not for recording a review |
| `complete` | autobahn-client | finish a task whose work is in a git repository, then delete its merged `task/<ref>` branches and (once selected and merged) its attempt-group branches |
| `complete_task` | autobahn | finish a task with no git repository |

The client's `dispatch`, `pickup`, `checkpoint`, `review_tier` and `complete`
act on the repository given as `repo_path`, else on the directory the client
was started in. Changing directory in your shell does not change which
repository they use; pass `repo_path` when the task's repository is not the
one the client started in.

Do not call `claim_task`, `release_task` or `write_handoff` on the server
directly for a task whose work is in a git repository; `pickup` and
`checkpoint` call them after the git step succeeds. Likewise, prefer
`autobahn-client`'s `dispatch` (with `workers` or `group`), `cancel_job`
(with a group id), `review_attempt` and `select_attempt` over the server's
group and review write tools.

`review_attempt` returns the review's id and verdict, not your findings or
claims; `select_attempt` returns the selection acknowledgement (`id`, `group`,
`task`, `chosen`, `ranking`, `handoff_id`, `task_state`, `created_at`), not
its `reason`; and `update_task`, `complete` and `checkpoint` return the
task's state and lease, not its body. `job_status` with a job id returns the
whole job with its handoff; with a group id it returns the `group` view and
the group's local jobs; with no job id it returns a brief list without
handoff bodies, so call it again with the job id for a finished job you are
about to review. `wait_job` returns the whole job or group view.

To compare several workers (or several samples of one worker) on the same
task from one base commit and one prompt, follow section 3 (Attempt groups)
instead of single-worker `dispatch` and `pickup`.

## Stopping a process

Do not use `pkill -f` or `killall`. Other jobs' workers and builds run on
this machine, and a pattern or a program name can match them: a worker
whose command puts `{prompt}` in its arguments carries its whole prompt
there, so `pkill -f "autobahn/pre-handoff"` meant for your own gate run
kills every such worker (AB-2359). Stop only the processes you started, by
the process ids you started them with, or with `cancel_job` for a job.

## 1. Dispatch

A headless worker suits a task that is well specified and checkable: the
body says what to change and the acceptance criteria name a command that
passes. It does not suit a task that needs judgement the task body does not
supply.

1. `list_workers`. Follow its `dispatch_policy`, if present, and pick a worker
   whose `notes` fit the task. A worker with `dispatchable` false cannot run
   headless (interactive-only, or it would bill per token); do not try to work
   around that.
2. If the task body would not let a stranger start, improve it with
   `update_task` first. The worker sees the task's title, body and
   acceptance criteria, the latest handoff, and the code; nothing else.
   A task that involves SystemsLab experiments also states who submits,
   the instance, the budget and what the handoff must name
   (`references/systemslab.md` in this skill's directory).
   A task that comes from research names in its body each research doc
   (`research/<ref>-<slug>`) and arXiv id it rests on, and says to read
   the doc before designing. The worker may run with `--no-skills`, so
   the body is the only place it learns that the research exists. A worker
   without the autobahn MCP tools (pi runs with `--no-mcp`) has no
   `read_doc`, so paste the doc's "What to try" section into the body.

   What the worker can reach depends on client.toml's `[isolation]`
   (`docs/design.md`, "Worker isolation"). Off, the default, the worker
   runs as you, with your credentials. On, it runs under a Seatbelt
   profile: no gcloud, aws, gh, ssh, keychain, token or browser
   credentials (`gcloud`, `aws` and `gh` are refused and named in the
   job's warnings), no writes under the home directory outside its job
   directory, no `git push`, no fetch of a private repository, no change
   to its repository's git config or hooks, no `ps`, `open` or Apple
   Events, no unix socket outside its job directory (so no ssh or gpg
   agent and no tmux), and no TCP service on this Mac but the autobahn
   server and the gateway (and ports granted in `[isolation]`). It works
   in a clone of its own that borrows the repository's objects, so its
   branches and stashes are its own and only the task branch is pushed.
   It can reach remote hosts, SystemsLab included, and build with its own
   `CARGO_HOME`. Put in the task body anything the worker would have
   fetched with `gh` or from a private remote. A dispatch whose sandbox
   self-test fails is refused and the task is left as it was.
3. The task must not be leased, including by you. If you picked it up,
   `checkpoint` with `release` first.
4. `dispatch` (with `repo_path` if needed), then `wait_job` until the job
   is no longer running. Claude Code moves a tool call that runs longer
   than 120 seconds to the background and reports its result later; pass a
   `timeout_seconds` under 120 and call `wait_job` again to keep waiting in
   the foreground. A job runs in its own supervisor process and keeps
   running when this client exits; after a restart, `job_status` lists it
   and `wait_job` waits on it. If its supervisor died, a recovery process
   kills what is left of it and may release the task (`docs/design.md`,
   "Job supervisors", subsection 2). The supervisor stops a worker that
   shows no progress (output, a commit, a handoff change or a running tool
   call) for the worker's `idle_timeout_minutes`, and any worker at its
   `max_minutes`. `job_status` with the job id shows `deadline_ms` and
   `last_progress_ms`; if a worker is waiting on something that prints
   nothing, `extend_job` moves its deadline out, up to the cap.
5. Keep every dispatched job watched until it ends: a `wait_job` call in
   the foreground, or a background agent or task that waits on it and
   reports back. Do not end a turn with a dispatched job that nothing is
   watching. Nothing reports a failed or timed-out job to you unless
   you are in `wait_job` or one of the hooks below runs.
   The plugin's hooks back this up (docs/agents.md, "Notices of failed
   jobs"): `autobahn-client notices` reports a job that failed, timed
   out, was canceled, is overdue or lost its supervisor, at session start,
   on each prompt, and at the end of a turn, once per session. When a
   notice arrives, handle that job as in step 6.
6. A job that succeeded leaves the task in `review` with the worker's
   handoff and pushed commit. The exception is an `experiment` task whose
   worker parked on SystemsLab experiments: it is left in `blocked`, the
   job's warnings say it parked, and a running autobahn-client dispatches
   it again when the experiments finish, for a project in client.toml's
   `[resume.projects]` (the `experiment` skill, "Reviewing a
   parked attempt"). A job that failed, timed out, was canceled
   or lost its supervisor leaves the task in the state it was dispatched
   from if that was `review` or `blocked`, otherwise in `ready`, with a
   handoff that says what happened. A job that never started its worker
   (a failed start, or a cancel or signal while queued) returns the task to
   the state it was dispatched from, `backlog` included. Read the task's state with `get_task` and its handoffs with
   `list_handoffs` rather than assuming them: a job that lost its lease
   (the server's sweeper moved the task) may have written no release at
   all (`docs/design.md`, "Job supervisors"). A handoff written after a
   failed push names the worktree on this machine that holds the work.
   If `job_status` with the job id shows `stopped_after_result: true`, the worker was
   stopped after its last result; check its handoff for work it meant to
   resume before accepting.

## 2. Review the result

Do not complete a task on the worker's word.

A task labelled `research-read` has no diff to review: review its doc and
answer its flag with the `research` skill, "Review".

Before reviewing, call autobahn-client's `review_tier` with the task, the
job's `base` and the worker's commit as `head` (after `pickup`, HEAD). It
returns `tier` (what the diff's rule gives), `use_tier` (the tier to review
at), the reasons and the `prompt_template` to record:

- `use_tier` T2, the default: a full review. Every review is T2 until
  client.toml's `[review] tiers` is on, and the owner decides when it is
  turned on (`decisions/2026-12-13-review-tiers` in the autobahn docs).
- `use_tier` T1: a light review. Give a fresh reviewer agent
  `references/review-t1.md` and nothing more; use the model `review_tier`
  returns in `model`, else the session's model.
- `use_tier` T0 (a version bump or a lockfile refresh): ask the owner
  whether to waive the review. Without their agreement, review at T1.

If `review_tier` fails, review at T2.

Record the review with `tier` set to the tier the review ran at (T1 or
T2). Whatever the tier, the pull request still needs its recorded
`/cs:review` before it merges; a T1 review does not replace it.

1. `pickup` the task to check out the worker's commit. If `pickup` refuses
   because another session of your actor holds the lease, that session is
   reviewing it: leave the review to it. Pass `take_over: true` only when
   that session has stopped, never in an unattended lead.
2. Read the diff from the commit the worker started from: the job's `base`
   (from `wait_job` or `job_status`), or the previous handoff's commit.
   Check every Done item in the worker's handoff against the diff; small
   models in particular claim work they did not do.
3. Run the commands under How to verify, and the acceptance criteria. For
   a task that submitted SystemsLab experiments, also do "Reviewing the
   attempt" in `references/systemslab.md`.

   Then check where each added or changed test's expected values come
   from, tests that expect an error first. Trace each asserted value to
   the task body, the acceptance criteria, a project doc or a derivation
   by hand that does not start from the code. A value that only the new
   code supports is a finding: blocking when it contradicts the task
   text, else a question to the worker. For a test that existed at the
   base and the diff edits or deletes, check against the task body that
   the test was wrong and not the code; the handoff should say why it
   changed.
4. Read the Open questions section of the worker's handoff, and of every
   earlier handoff on the task that the worker did not answer. Sort each
   question into one of three kinds:
   - The next worker or an experiment answers it: leave it.
   - You, the lead, can answer it: answer it in the task body
     (`update_task`) or in the next dispatch's handoff.
   - Only the owner can answer it (a product decision, money, hardware,
     anything outside the repository): ask the owner. Attended, ask in the
     session now — in Claude Code use AskUserQuestion, with the question,
     the options and your recommendation; elsewhere ask in the same form
     in chat. When they answer, record the answer in the task body. If
     they defer it, file the question with `ask_owner`, so they can answer
     it in the web inbox later. When nobody watches the session, do not
     AskUserQuestion: file a decision with `ask_owner`, and something only
     the owner can do with `ask_owner` and `kind: "action"`.

   A lead never leaves `needs-owner` on a task without an open question,
   and converts a labelled task without one on sight; `ask_owner` adds the
   label itself, and adding it without asking is forbidden. The full
   contract (decisions, actions, dated reminders, conversion) is "Owner
   questions" in the `lead-resume` skill's `references/unattended.md`. An
   open owner question is what makes the web overview show the project as
   "Needs you", whatever state its task is in; any other open question
   shows as "With lead" only when the project's `lead.enabled` is false;
   with it true, the overview does not show it. Do not leave an owner
   question only in a handoff: nobody asks the owner about it until
   someone does.
5. Record the review with autobahn-client's `review_attempt`, before
   step 6. It takes the server's `review_attempt` arguments and records
   the reviewer's usage with them. It is the label that decides whether
   the run becomes training data, so be exact:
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
   - `tier`: the tier the review ran at, from `review_tier` (T1 or T2).
     It sets `prompt_template` to `cs:review/t1` or `cs:review/t2`, which
     `project_usage` rolls up as `review_templates`. A reviewer recorded
     through the server's `review_attempt`, which has no `tier`, passes
     `prompt_template` `cs:review/t1` or `cs:review/t2` by hand.
   - `prompt_template` and `prompt_template_version`: for
     reviewer comparison by (model, prompt). With `tier`, omit
     `prompt_template` or pass the tier's template; `prompt_template_version`
     is still the brief's hash. Without `tier`, if your review brief comes
     from a fixed file committed in a git repository, `prompt_template`
     is the skill's name as listed (for example `cs:review`) and
     `prompt_template_version` is the 64-character hash printed by
     `(cd "$(git rev-parse --show-toplevel)" && git cat-file -e HEAD:<path> && git diff --quiet HEAD -- <path> && git show HEAD:<path> | shasum -a 256 | cut -d' ' -f1)`,
     run anywhere in the repository with `<path>` relative to its root
     (`sha256sum` in place of `shasum -a 256` prints the same hash). If
     it prints no hash, the file is missing, uncommitted or modified:
     omit both. Omit both too when the brief is not a fixed file. Do not
     send empty strings.
   - `reviewer_agent_id`: the agent id of the Claude Code subagent (the
     Agent tool) that did the review, from the Agent tool's result. The
     client reads the agent's usage since its last recorded review from
     its transcript, so a re-review by the same agent through
     `SendMessage` records only the new round. Use the same agent id for
     every round it reviews. Do not pass `subagent_usage`'s result as
     `usage`: it is the agent's whole transcript and counts earlier rounds
     again.
   - `no_usage_reason`, only when no subagent did the review (you
     reviewed in your own turns): one line saying so. A review with
     neither `reviewer_agent_id`, `usage` nor `no_usage_reason` is
     refused. `usage` is for a reviewer that is not a Claude Code
     subagent on this machine and reports its own; do not type numbers.
   - A re-review after your own fixes, or a pre-merge review with no
     attempt (a release PR, a pin bump), has no `review_attempt`. Its
     subagent's usage is counted as this session's lead usage by
     `record_lead_usage`, so nothing more is needed.
   - `attempt`: the job's `attempt` id, from `wait_job` or `job_status`.
     If the job has none and its warning says the attempt was kept, it is
     uploaded when the client next starts and then appears in
     `list_attempts`; otherwise the run cannot be reviewed. Do not review
     another attempt in its place.
6. If it passes, open the pull request from the worker's branch `task/<ref>`
   itself (not a new branch, so GitHub's delete-on-merge removes it), merge
   it, then call `complete` with a summary that says what you checked. It
   completes the task and deletes the task's merged branches; read
   `git.warnings` for any it kept. For a task with no git repository, call
   `complete_task`.
   If not, `checkpoint` with `release` and a handoff (the format in the
   `autobahn` skill) whose Left to do lists each finding, then dispatch
   again or leave it for someone else.

## 3. Attempt groups

An attempt group runs several dispatched jobs on one task from one base
commit and one stored prompt, one after another (stage 1), each pushing to
its own branch `task/<ref>-<group id>-<job id>` (lowercase `<ref>`) with a
group handoff. Follow `references/attempt-groups.md` in this skill's
directory for the full procedure (dispatching, extending, replacing failed
slots, abandoning, reviewing, `select_attempt`, and `complete` cleanup).

Three owner rules apply to every attempt group:

1. **Alternate worker order between groups.** Stage 1 runs slots one after
   another, so when comparing workers across tasks, alternate the order of
   `workers` from one group to the next so neither worker is always in slot 0.
2. **Never merge a group attempt before `select_attempt`.** Once an earlier
   slot's work is on `main`, a later slot (or a newly added slot) can see it;
   the twin-pair trial hit this directly. Even after a group finishes, record
   `select_attempt` before merging any attempt.
3. **With three or more accepted attempts, rank all of them.** Pass `ranking`
   to `select_attempt` covering every accepted attempt (required by the
   server whenever three or more attempts are accepted, including when
   `chosen` is `null`).

Summary of the flow (details in `references/attempt-groups.md`):

1. **Dispatch:** `dispatch(task, workers: ["a", "b"])` (or `samples`),
   alternating worker order between groups. Watch with
   `wait_job(job: "<group id>")` and `job_status(job: "<group id>")`. Extend
   or re-run an external-failure slot on an `open` (unleased) or unselected
   `finished` group with `dispatch(task, group: "<group id>", workers: [...],
   replaces?)`; cancel a whole group with `cancel_job(job: "<group id>")`.
2. **Review without `pickup`:** Read `get_group(group)` and each job's
   handoff. For each succeeded, non-`replaced` attempt, fetch `code.branch`
   into a detached worktree, diff from `group.base_commit`, check claims and
   acceptance commands, inspect `sibling_refs` on slot 1+, and record
   `review_attempt` (`autobahn-client`). Do not call `pickup` to review a
   group's attempts, and do not edit task text with `update_task` while the
   group is `open`.
3. **Select:** Once every succeeded, non-`replaced` attempt has a review and
   the task has no lease, call `autobahn-client`'s `select_attempt` (with full
   `ranking` whenever 3+ attempts are accepted). It deletes no branches.
4. **Merge and complete:** Only after `select_attempt` succeeds, open and
   merge the PR from the chosen attempt's branch (`code.branch`), then call
   `autobahn-client`'s `complete` (state `done`) to delete the chosen and
   not-chosen group branches and clean worktrees (check `git.warnings`).
