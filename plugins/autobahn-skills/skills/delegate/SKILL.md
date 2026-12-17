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
| `update_task` | autobahn | edit a task's body or acceptance criteria |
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

1. `pickup` the task to check out the worker's commit.
2. Read the diff from the commit the worker started from: the job's `base`
   (from `wait_job` or `job_status`), or the previous handoff's commit.
   Check every Done item in the worker's handoff against the diff; small
   models in particular claim work they did not do.
3. Run the commands under How to verify, and the acceptance criteria. For
   a task that submitted SystemsLab experiments, also do "Reviewing the
   attempt" in `references/systemslab.md`.
4. Read the Open questions section of the worker's handoff, and of every
   earlier handoff on the task that the worker did not answer. Sort each
   question into one of three kinds:
   - The next worker or an experiment answers it: leave it.
   - You, the lead, can answer it: answer it in the task body
     (`update_task`) or in the next dispatch's handoff.
   - Only the owner can answer it (a product decision, money, hardware,
     anything outside the repository): add the label `needs-owner` to the
     task, then ask the owner in the session now. In Claude Code use
     AskUserQuestion, with the question, the options and your
     recommendation; elsewhere ask in the same form in chat. When they
     answer, record the answer in the task body and remove the label. If
     they defer it, leave the label on.

   `update_task` with `labels` replaces the whole list, so pass the task's
   existing labels with `needs-owner` added or removed. The label is what
   makes the web overview show the project as "Needs you"; any other open
   question shows as "With lead". A blocked task shows as neither, labelled
   or not, because the owner cannot act on it yet; keep the label on and ask
   when it is unblocked. A task that waits only on the owner is not blocked:
   leave it ready or in backlog with the label. Do not leave an owner
   question only in a handoff: nobody asks the owner about it until someone
   does.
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
commit and one stored prompt, one after another (stage 1), each under the
task's ordinary lease. Each job pushes to its own branch
`task/<ref>-<group id>-<job id>` (never `task/<ref>`) and records a group
handoff, which never becomes the task's current handoff. Attempt groups do
not support `experiment` tasks, and require a repository URL (the latest
handoff's `repo`, `repo_url`, or the project's `repo`).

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

### 3.1 Dispatch, extend or abandon a group

1. Run `list_workers`, make the task body self-sufficient, and confirm the
   task is not leased (same preconditions as section 1 steps 1–3).
2. Call `dispatch` with `task` and `workers` (instead of `worker`):
   - Two or more workers: `dispatch(task, workers: ["a", "b"])` (at most 32
     jobs per group; `worker` cannot be combined with `workers` or `group`).
     Alternate the order of `workers` relative to the previous group.
   - Repeated samples: `samples` repeats each listed worker that many times
     (default 1; one worker requires `samples` of 2 or more, e.g.
     `dispatch(task, workers: ["w"], samples: 3)`). With multiple workers,
     slots run in order `a, a, b, b`.
   - `base` (optional): commit SHA reachable from a branch on the task's
     remote. Default: what a single dispatch would start from, resolved once.
   - `handoff` (optional): `"latest"` (default, puts the task's latest
     non-group handoff in the prompt) or `"none"` (omits it). When the latest
     handoff has a commit and `base` differs from it, you must pass
     `handoff: "none"`, or `dispatch` refuses.
   - `repo_path` and `repo_url` (optional): as in single dispatch (`repo_url`
     only for a task with no handoff whose repository differs from the
     project's `repo`).
   `dispatch` returns a group view with its `group` id (starting with `g`),
   `state`, `base`, `jobs` and `planned` slots. Slot 0 starts now; the
   client's background resume loop dispatches each next `planned` slot at
   `[resume] interval_minutes` (default 5) once the prior job ends and
   uploads its attempt.
3. Watch the group with `wait_job(job: "<group id>")` (keep `timeout_seconds`
   under 120 in Claude Code) and check it with `job_status(job: "<group id>")`.
   `wait_job` returns when a job ends, the group is no longer `open`, it
   needs the lead, or the timeout expires (`returned` says which).
   - While a group is `open` or `abandoning`, an early successful job moves
     the task to `review`, but the server refuses `pickup` and any move to
     `done`. Wait until `state` is `finished` (or `abandoned` with at least
     one attempt) before selecting.
   - If `job_status` shows `needs_lead` (a slot had `start_failures`, the
     resume pass stopped on a refusal such as changed task text or missing
     env, a `claimed` slot stalled with no lease, or `[resume] interval_minutes = 0`),
     fix the cause and call `dispatch(task, group: "<group id>")` alone to
     clear the stop and start the lowest `planned` slot.
4. **Extending a group or re-running a failed slot:**
   - Prefer `dispatch(task, group: "<group id>", workers: [...])` (do not pass
     `samples`, `base`, `handoff` or `repo_url` with `group`; those are set
     only when creating a group). It checks prompt length, calls the server's
     `add_group_jobs` with a `request` id saved in the group file (so retries
     after a lost response never add slots twice), and dispatches the lowest
     `planned` slot. Both modes work on an `open` or unselected `finished`
     group, reopening a `finished` group to `open`:
     - Without `replaces`: adds one `planned` slot per worker.
     - With `replaces: "<job id>"` and **exactly one** worker in `workers`:
       re-runs a job that failed for a reason outside the worker (gateway
       outage, full disk, lost lease, canceled slot, or stalled `claimed`
       slot with no lease). The old slot becomes `replaced` (excluded from
       selection and DPO pairs) and the new job starts from the group's base
       and prompt.
   - Call the server's `add_group_jobs(group, request, workers, replaces?)`
     directly only when not using the originating client's `dispatch`; pass a
     unique `request` id and reuse it unchanged on retry. It is refused while
     the task has a lease, once the group has a selection, on an `abandoning`
     or `abandoned` group, or when reopening an older `finished` group behind
     a newer counting group (the refusal names the newer group and what to do
     next).
5. **Canceling or abandoning:**
   - To stop one running job and let the next planned slot run, call
     `cancel_job(job: "<job id>")`.
   - To cancel the whole group, call `cancel_job(job: "<group id>")`. It
     calls `abandon_group` on the server (blocking any later slot), kills the
     running job on this machine, and deletes the local group file once
     `abandoned`.
   - To abandon with a custom `reason` (up to 4 KiB) — for example, to close
     an unselected `finished` group you will not select from, or a group from
     another machine — call the server's `abandon_group(group, reason)`
     directly. On an `open` group with a lease set, the group becomes
     `abandoning` and transitions to `abandoned` when the lease clears; on a
     `finished` group, it requires no lease. Once a group has a selection,
     `abandon_group` and `cancel_job(<group id>)` are refused.

### 3.2 Review each attempt without `pickup`

Do not call `pickup` to review a group's attempts: `pickup` is refused while
the group is `open` or `abandoning`, checks out the latest non-group handoff
(not an attempt branch) once the group finishes, and takes a lease that makes
`select_attempt` refuse. Never merge any attempt before `select_attempt`. If
you review an early slot while the group is still `open`, do not edit the
task's title, body or acceptance criteria with `update_task` until the group
finishes, or the resume pass stops on changed task text.

1. Call `get_group(group)` (use `list_groups(task: "<ref>")` if you need the
   group id; `list_groups` returns groups newest inserted first by row id).
   `get_group` returns `group` (including `base_commit`, `repo`, `state` and
   `slots`), `attempts` (each with `id`, `job_id`, `worker`, `slot`,
   `started_at`, `outcome`, `code` `{repo, branch, commit}`, `sibling_refs`,
   `default_branch_commit` — the remote default-branch head at job start —
   and newest `verdict`), and `selection`. Read each job's handoff with
   `job_status(job: "<job id>")` or `list_handoffs(task)` (group handoffs
   carry `group`).
2. Review every attempt that succeeded and is not `replaced` (failed and
   replaced attempts need no review, though they may be reviewed):
   - Fetch the attempt's branch (`task/<ref>-<group id>-<job id>`) from the
     remote matching `group.repo` (usually `origin`) and check out its commit
     in a detached worktree so you do not disturb the main working tree or
     claim the task:
     `git fetch <remote> <branch>` then
     `git worktree add --detach <temp-path> <commit>`.
   - Call `review_tier` with `task`, `base` (`group.base_commit`), `head`
     (`code.commit`), and `repo_path` if needed.
   - Read `git diff <base_commit>..<commit>`, check every `Done` and
     `Decisions` claim in that job's handoff, run `How to verify` and the
     acceptance commands, and sort `Open questions` (section 2 steps 2–4;
     wait until the group finishes before editing the task body with
     `update_task`).
   - On attempts in slot 1 or later, check `sibling_refs`: `server` entries
     are expected (from routine `get_task` calls reading task history), while
     `input`, `other` or `unclassified` entries mean a sibling job id
     appeared in tool inputs, non-autobahn tool output (such as `git fetch`
     or reading a sibling job directory) or model text. `sibling_refs` is a
     signal rather than an automatic rejection: inspect that job's local
     trajectory under `<state_dir>/jobs/<job id>/trajectory/` while reviewing
     (gc prunes uploaded trajectories after `[gc] uploaded_retention_days`,
     default 1 day) to see whether the worker used the sibling's work, and
     record what you found in the `select_attempt` `reason` (or a task
     progress note).
   - Record the verdict with `autobahn-client`'s `review_attempt` (section 2
     step 5), passing that attempt's `id`, `verdict`, `claims`,
     `corrected_handoff` if needed, `tier` and `reviewer_agent_id` (or
     `no_usage_reason` / `usage`).
   - Remove the temporary review worktree (`git worktree remove <temp-path>`).

### 3.3 Select the winner (`select_attempt`)

Once every succeeded, non-replaced attempt has a review and the task has no
lease, call `autobahn-client`'s `select_attempt`:

- **Client wrapper behavior:** `autobahn-client`'s `select_attempt` forwards
  to the server's `select_attempt`, defaults `agent` to the client's
  configured `--agent` (the server's tool requires `agent`), prefers Codex's
  `_meta["x-codex-turn-metadata"].model` over the `model` argument when
  present, is refused inside a dispatched worker (`AUTOBAHN_WORKER`), and
  deletes no branches.
- **Arguments:**
  - `group`: the group id.
  - `chosen`: an accepted attempt id (must have succeeded, not be `replaced`,
    have newest review `accept`, and have a pushed commit), or `null` if no
    attempt goes forward.
  - `ranking` (optional): ordered list of tiers of accepted attempt ids, best
    first (for example `[["a1"], ["a2", "a3"]]`; a tier with more than one id
    is a tie, and `chosen` must be in the first tier). **When three or more
    attempts are accepted, `ranking` is required and must list every accepted
    attempt** (including when `chosen` is `null`; a partial ranking is
    refused). With 0–2 accepted attempts, omitting `ranking` defaults to `[]`
    (for 0), `[[a1]]` (for 1), `[[chosen], [the other accepted attempt]]`
    (for 2 with a chosen attempt), or one tier of all accepted attempts when
    `chosen` is `null`. Omit rejected and failed attempts.
  - `reason` (required, at most 4 KiB): why `chosen` won — or for a first-tier
    tie, why `chosen` goes forward, or for `chosen: null`, why none does.
  - `model` (required): your model id (overridden by Codex turn metadata when
    present). `agent` (optional on `autobahn-client`): defaults to `--agent`.
- **Effects and preconditions:** Server-enforced preconditions: a trusted
  actor with `can_accept` that did not run a job in the group; every
  succeeded, non-replaced attempt has a review; no lease on the task; no
  other `open` or `abandoning` group; and a group that is `finished` or
  `abandoned` with at least one attempt.
  - With a chosen attempt, the server writes a non-group selection handoff
    pointing at that attempt's `{repo, branch, commit}` so `pickup` or a
    later `dispatch` starts from it.
  - With `chosen: null`, the task moves to `ready` (and if this group's
    earlier selection handoff is still current, a handoff at the group's base
    replaces it).
  - Calling `select_attempt` again on the same group records a new selection
    that supersedes the previous one.
- **Newer groups and `earlier_selectable_group`:** `select_attempt` refuses
  any group older (by insertion order, `rowid`) than the task's newest
  counting group, ignoring a newer group that never ran (`abandoned`, with no
  attempt, and every remaining slot `canceled`). When a newer counting group
  blocks selection, the error names it and the next step (`select on <id>`,
  `select on <id> once it ends`, or `select on <id> once its attempt arrives,
  or start a new group`). Conversely, `get_task` shows the newest group even
  if it was abandoned with no attempt; `select_attempt` refuses that group and,
  when an earlier group on the task can take a selection (the newest earlier
  `finished` or `abandoned`-with-attempt group not blocked by a live or newer
  counting group), the error names it (`group <id> (<state>) takes a
  selection`). Use `list_groups(task: "<ref>")` to inspect all groups of a
  task in insertion order.

### 3.4 Merge the chosen branch and complete

Only after `select_attempt` succeeds:

1. If you chose an attempt: open the pull request from the chosen attempt's
   branch `task/<ref>-<group id>-<job id>` itself (not a new branch), run the
   pre-merge review, merge it into the default branch, and call
   `autobahn-client`'s `complete` (default `state: "done"`, with `repo_path`
   if needed; no `pickup` lease is required for a trusted actor) with a
   summary. (If you need to make follow-up edits on the chosen attempt before
   merging, `pickup` now checks out the selection handoff's commit and
   branch.)
2. `complete` (with `state: "done"`) reads the task's groups (ignoring newer
   never-ran abandoned groups). Once the newest counting group has a
   selection and the chosen branch is in the remote's default branch (by
   ancestor, `merge-tree`, or merged GitHub PR — including if GitHub deleted
   the branch on merge), `complete` deletes the chosen branch and all
   not-chosen group branches (`task/<ref>-<group id>-<job id>`) across all
   groups of the task — on the remote (using `--force-with-lease` against
   each not-chosen attempt's recorded commit, keeping any branch that moved
   with a warning), locally, and their clean job worktrees (including
   detached worktrees without unpushed commits beyond the attempt). Read
   `git.warnings` for anything kept and `git.deleted_remote_group_branches`
   for deleted remote group branches. If no selection exists, or while the
   chosen branch is not yet in the default branch, `complete` keeps all group
   branches and names them in `git.warnings`.
3. If `chosen` was `null`: the task is back in `ready` with its group
   branches kept in place. A first `chosen: null` selection writes no
   handoff, so the next worker sees only the task's title, body, acceptance
   criteria and existing latest handoff; record any guidance for the next
   attempt with `update_task` (or via `pickup` + `checkpoint` with
   `release`), then start a new group (alternating worker order if comparing
   workers), dispatch a single worker, or `pickup` the task. If you later
   `complete` the task as `done` while the newest selection is
   `chosen: null`, `complete` deletes all group branches as not-chosen.
