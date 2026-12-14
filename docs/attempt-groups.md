# Attempt groups

Status: design (AB-518). Nothing here is implemented. The owner approves it
before the implementation tasks at the end are started. Bare file names are
`dispatch.rs`, `supervisor.rs` and `complete.rs` in
`crates/autobahn-client/src`, `tasks.rs`, `handoffs.rs`, `training.rs` and
`attention.rs` in `crates/autobahn-server/src/service`, and `dataset.rs` in
`crates/autobahn-server/src`. Section names in quotes are sections of
`docs/design.md`. Line numbers are to commit 9504eb3.

An attempt group is several dispatched jobs of one task, each started from
the same base commit with the same prompt, followed by a recorded choice
among their attempts. A lead running a model trial uses it to compare
workers on the same problem. The training export uses it for preference
pairs.

The design has two stages. Stage 1 runs a group's jobs one after another,
each under the task's ordinary lease, and needs no change to leases,
locks or recovery. Stage 2 runs them at the same time under per-job leases.
Sections 1 to 8 answer the task's questions for stage 1 and say where stage
2 differs; "Stage 2: concurrent jobs" has the lease design. The
recommendation is to build stage 1 and decide on stage 2 from its results.

## What happens today

- One task has one lease (`tasks.lease_actor_id`, "Task leases").
  `dispatch` refuses a task with a lease or with an unfinished job in the
  state directory (`dispatch.rs:932-960`).
- A job starts from the latest handoff's commit, else the tip of the
  remote's default branch, else `HEAD` with a warning
  (`dispatch.rs:1754-1855`). It pushes to the handoff's branch, else
  `task/<ref>`. A second dispatch after the first job ends therefore starts
  from the first job's pushed commit, and its prompt carries the first
  job's handoff.
- The prompt is `render_prompt(reference, task, latest handoff)`
  (`dispatch.rs:3871`), so it contains the task's ref and title, and the
  handoff's body whenever there is a handoff.
- `dpo_attempts.jsonl` pairs an accepted and a rejected attempt with the
  same task, base commit and `prompt_sha256` (`dataset.rs:933-940`). Each
  job's handoff goes into the next job's prompt, so no two dispatched jobs
  share a prompt and the file is empty for client-recorded attempts
  ("Exporting").

A model trial works around this with a twin task per problem: the same
body, the label `trial-twin`, and " (trial twin of X-N)" in the title. The
lead pins the base by claiming each task and releasing it with a handoff
whose code is `{branch: "main", commit: <base>}`, and dispatch fails if that
branch is not on the remote. On 2026-12-14 there were 23 such tasks across
six projects (`search_tasks label=trial-twin`). The twins cost a duplicate
task per problem, a pinning handoff that also lands in both prompts, labels
removed by hand, the result recorded in a doc outside autobahn, and
branch-config warnings between concurrent jobs (AB-193). A twin's prompt
differs from its original's in the ref, the title and the body's first
line, so twin attempts can never form a same-prompt pair.

## Success criterion and non-goals

The design has worked when a round of the model trial runs with no new
`trial-twin` task, the choice and its reason are on the task, and
`groups.jsonl` has one record per problem in the round.

Non-goals:

- Groups that span state directories or machines.
- Groups of experiment tasks. Park and resume ("Experiments") re-dispatches
  one job per task. Reopen when a model trial compares experiment workers.
- Groups of tasks without a git repository. Dispatch needs one today.
- Linking existing twin tasks (section 8).

## Alternatives

| Option | What it costs | Why not chosen |
|---|---|---|
| Keep twin tasks | Nothing to build | The costs listed above; no same-prompt pairs. |
| `base` and `handoff` arguments on single dispatch, attempts tagged by a group id, no selection call | Small client and server change | The choice is still kept outside autobahn, and nothing ties the jobs to one prompt or stops a lead from mixing bases in a group. Stage 1 is this plus the group record and `select_attempt`. |
| Stage 1: sequential jobs under the ordinary lease | A group record, a handoff flag, `select_attempt`, an export file | Chosen first. Wall time is the sum of the jobs. |
| Stage 2: concurrent jobs under job leases | New lease kind, every lease-gated call, recovery's lease check, the sweeper | Designed below; built only if stage 1's wall time is a problem. |
| Replay tasks offline, as `docs/journal/2026-12-02-inkling-vs-qwen-pi-local.md` did on SystemsLab | A replay harness | Gives comparisons, not attempts on the live task with reviews; the trial merges the winner's code. |

The choices that are hard to reverse are the server schema (section 1),
the MCP calls `select_attempt`, `list_groups` and `get_group` and the new
`dispatch` arguments (sections 2 and 5), the branch name (section 3), and
the `groups.jsonl` format (section 7). Each is named in its section.

## Overview (stage 1)

```
dispatch(task, workers: [a, b], base?, handoff?)     lead's client
  -> create_group on the server: base, prompt hash, planned workers
  -> job a dispatched as today, from the group's base and prompt
       branch task/<ref>-<job a>; its handoff is a group handoff
  job a ends: task to review (or back to its prior state)
  -> job b dispatched by the client's group loop, same base, same prompt
       branch task/<ref>-<job b>
  job b ends: task to review; group finished
lead reviews each attempt (review_attempt)
lead calls select_attempt(group, chosen, ranking, reason)
  -> a selection handoff pointing at the chosen commit
lead merges the chosen branch; complete deletes the other attempts' branches
```

## 1. Leases

Stage 1: no change. Each job claims the task with its worker's token, holds
the ordinary task lease, renews it and releases it, exactly as a single job
does. The recovery design (S1 to S14 of "Stage 2: recovery that finishes
jobs") applies unchanged, because each job's claim, renewals and release
are the events it reads today.

What is new on the server:

- `attempt_groups`: `id` (chosen by the client, in the job id's form),
  `task_id`, `created_by`, `created_at`, `repo`, `base_commit`,
  `handoff_id` (the handoff the prompt carries, or null), `prompt_sha256`,
  `workers` (the planned list, JSON), `state` (`open`, `finished`,
  `abandoned`).
- `group_selections`: `id`, `group_id`, `actor_id`, `agent`, `model`,
  `chosen_attempt_id` (nullable), `ranking` (JSON), `reason`,
  `handoff_id` (the selection handoff), `created_at`.
- `attempts.group_id`, `attempts.replaces_attempt_id` (nullable).
- `handoffs.group_id` (nullable). A handoff with it set is a group handoff.

A group handoff is never the task's current handoff. Every query that picks
the newest handoff skips it: `latest_handoff` (`handoffs.rs:310`),
attention's open-questions query (`attention.rs:388-394`), the sweeper's
`handoff_since_claim` (`tasks.rs:877-886`), and the web UI's task page. The
implementation lists each in its PR. Without this, the next job of the
group would start from the previous job's commit and carry its handoff in
its prompt. `list_handoffs` returns group handoffs with their group id.

`release_task` and `write_handoff` take an optional `group`. The server
accepts it only from an actor whose claim of the task carried the same
group (the claim's `agent.session_id` is the job id today; the claim gains
`group`), and stores the handoff with `group_id`. `record_attempt` stores
`group_id` from the job; its claim check is unchanged.

Calls added:

| Call | Caller | Effect |
|---|---|---|
| `create_group(task, group, repo, base_commit, handoff_id, prompt_sha256, workers)` | a trusted actor with `can_claim` | Refused for a proposed, done or canceled task, or while the task has another group in `open`. Idempotent on `group`: a repeat with the same arguments returns the group. Records `group_created`. |
| `abandon_group(group, reason)` | the creator or a trusted actor | `open` to `abandoned`. No further job of the group may be dispatched. Records `group_abandoned`. |

## 2. Dispatch shape

autobahn-client's `dispatch` gains four optional arguments. Called with
`worker` and none of them, it is unchanged.

```
dispatch(task, workers: ["claude", "pi-local"], base?: "<sha>", handoff?: "latest" | "none")
dispatch(task, workers: ["pi-local"], samples: 3)
dispatch(task, group: "<group id>")                        # next planned job
dispatch(task, group: "<group id>", workers: ["pi-local"], replaces?: "<job id>")
```

- `workers` with two or more entries, or one entry with `samples` of two or
  more, makes a group. `worker` and `workers` together, or `workers` with
  one entry and no `samples`, are refused ("use worker").
- `samples: n` repeats each listed worker `n` times (section 6).
- `base` is a commit id. It must resolve to a commit reachable from a
  branch on the task's remote after a fetch, the check `pickup` makes for a
  handoff's commit. Without it, the base is chosen as today and resolved to
  a full commit id once. No branch is pinned.
- `handoff` decides what the prompt carries: `latest` (default) the task's
  latest handoff, `none` no handoff. When the latest handoff has a commit
  and `base` differs from it, `handoff` must be given as `none`; otherwise
  the prompt would describe work the worktree does not have, and the
  dispatch is refused with that reason.
- `group` alone dispatches the group's next planned job. `group` with
  `workers` adds jobs or re-runs one (section 4).

Order of work for a new group:

1. Every check that refuses a single dispatch runs for every listed worker
   before anything is written: policy, token, environment, gateway,
   `whoami`. One refusal refuses the group with the task unchanged.
2. The base and the handoff are resolved and the prompt is rendered once.
   `create_group` records the base, the handoff's id and the prompt's
   sha256.
3. The first job is dispatched as a single job with that base, prompt and
   group. Its claim carries `group`, so its release writes a group handoff.

The result:

```json
{
  "group": "<group id>",
  "task": "AB-518",
  "base": {"repo": "<url>", "commit": "<sha>"},
  "jobs": [
    {"id": "<job id>", "worker": "claude", "branch": "task/ab-518-<job id>", "phase": "running"}
  ],
  "planned": ["pi-local"]
}
```

The next job. The client's background loop that resumes parked experiment
tasks (`experiment.rs`, `resume`) gains a second duty, for every project
and not only those in `[resume.projects]`: for each `open` group created by
this client whose last job ended and whose task has no lease, it
dispatches the next planned worker with `dispatch(task, group)`. Without a
running client, the lead calls that itself. When every planned job has an
attempt, the server sets the group `finished`. A job whose attempt was not
uploaded (kept in `attempt.pending.json`) leaves the group `open` until a
client start uploads it, or until the lead re-runs the job.

Every job of a group re-renders the prompt from the task and the group's
`handoff_id`, and is refused if the sha256 differs from the group's: the
task's text changed after the group started, and the attempts would no
longer share a prompt. The lead then abandons the group or reverts the
edit.

`max_jobs`: each job counts against its worker's cap and queues as today
(subsection 4 of "Job supervisors"). Because stage 1 runs one job of a
group at a time, a queued job delays the group and nothing else.

`wait_job` and `job_status` accept a group id and return the group: its
base, its state, every job's view and the planned workers left. A repeated
`dispatch` after an interrupted one behaves as today: `create_group` is
idempotent on the id the first call chose, and the first job's control
directory, written before its claim (`create_ctl` at `dispatch.rs:1015`,
before `claim_task` at `dispatch.rs:1037`), records the group id, so the unfinished-job scan
finds it and names the group in its refusal.

## 3. Branches

Every group job's local and remote branch is `task/<ref>-<job id>`, created
at the group's base with `git worktree add -b task/<ref>-<job id> <base>`.
A group job never pushes to `task/<ref>` or to the handoff's branch. Job
ids are unique, so two jobs of one task never collide, and every push makes
a new branch, so `choose_push`'s `Replace` and `Side` plans
(`dispatch.rs:2598-2617`) do not arise. The job-branch record for such a
branch has merge `refs/heads/task/<ref>-<job id>`, which the record rule
("Shared repository state") already matches.

The name is also the form of today's side branch, `<remote_branch>-<job
id>`, which a single job pushes when the remote branch moved. On the remote
the two are told apart only through the attempt that names the branch
(`list_attempts`, `get_group`). A distinct name such as
`task/<ref>-g<group>-<job id>` would separate them at the cost of the
255-byte file-name limit on records (`shared_state::MAX_JOB_BRANCH_LEN`)
being reached sooner. Not decided; see the end.

In stage 1 the jobs of a group do not overlap, so AB-193's warnings do not
arise between them. In stage 2 they do, and AB-193 lands first.

What gets deleted, all by `complete` with state `done`, in addition to what
it deletes today:

- For every attempt of the task's groups that is not the newest
  selection's chosen attempt: the remote branch with `git push
  --force-with-lease=<branch>:<attempt's commit> --delete`, the local
  branch, and the job worktree when clean. A branch whose tip moved since
  the attempt was recorded is kept and named in a warning.
- The chosen attempt's remote branch, when its work is in the default
  branch by the three tests `complete` uses for `task/<ref>`.

`select_attempt` deletes nothing, so a later selection can still name any
attempt and `pickup` can fetch its branch. A project that is not opted in
to training stores no diff, so after `complete` a not-chosen attempt's code
is gone from the remote's branches.

## 4. Task state

Each job moves the task as a single job does today: `claim_task` to
`in_progress`, then to `review` when it succeeded, else to `lost_state` of
the state it was dispatched from (`supervisor.rs:1024-1029`: `review` and
`blocked` stay, anything else goes to `ready`). A `blocked` task can be
dispatched and stays `blocked`, as today.

So the task is in `review` after the first successful job, while later
jobs are still planned. The group's state says whether it is complete:

| Group state | Meaning | Changes on |
|---|---|---|
| `open` | jobs planned or running | `create_group` |
| `finished` | every planned job has an attempt | the server, on the last planned attempt |
| `abandoned` | no more jobs | `abandon_group` |

A lead must not review and complete the task while its group is `open`;
`complete_task` to `done` is refused while the task has an `open` group,
and `get_task` shows the group and its state.

Re-running a job. A job that failed for a reason outside the worker (a
gateway outage, a full disk, a lost lease) is re-run with
`dispatch(task, group, workers: [w], replaces: <job id>)`:

  replaced job's attempt is `failed` or was never uploaded.
  replaced job's attempt is `failed`.
- The new job starts from the group's base with the group's prompt (the
  hash check in section 2).
- The replaced attempt is kept with `replaced_by` set. It is still listed
  and can still be reviewed. The export leaves it out of pairs (section 7).
- `group` with `workers` and no `replaces` adds a job for another sample.
  It is planned at the end of the group's list and reopens a `finished`
  group.

Whether a failure was outside the worker is the lead's judgement. The
server records only that the lead replaced the attempt.

## 5. Choosing

A new call, `select_attempt`, on the server and in autobahn-client. It is
separate from `review_attempt` because a review judges one attempt and a
selection compares the attempts of a group.

```
select_attempt(
  group,
  chosen: "<attempt id>" | null,
  ranking?: [["<attempt id>"], ["<attempt id>", "<attempt id>"]],
  reason: "<text>",
  agent, model
)
```

Rules, checked by the server:

- The group is `finished`.
- Every attempt of the group that succeeded and is not replaced has a
  review. Failed attempts need none.
- `chosen`, when set, is an attempt of the group whose newest review is
  `accept`. `null` means no attempt goes forward. It is allowed when no
  attempt is accepted, and when the lead decides against every accepted
  one; the reason says why.
- `ranking` is an ordered list of tiers of accepted attempts, best first.
  `chosen` must be in the first tier. A first tier with more than one
  attempt is a tie: the attempts were judged equally good, and `chosen` is
  the one that goes forward for another reason, which the reason gives.
  Without `ranking`, the default is `[[chosen], [every other accepted
  attempt]]`. Rejected and failed attempts rank below every accepted one
  and are not listed.
- `reason` is required, at most 4 KiB.
- The caller has `can_accept` (worker actors do not) and is not an actor
  of any job in the group.

Effects, in one database transaction:

- A row in `group_selections`. A later `select_attempt` on the same group
  records a new row and the newest one counts, as for reviews, until the
  task is `done` or `canceled`.
- With a chosen attempt, a task handoff inserted directly (not through
  `write_handoff`, whose lease rules do not fit a task nobody holds),
  authored by the selecting actor: its code is the chosen attempt's `{repo,
  branch, commit}`, and its body is a first line naming the group, the
  chosen attempt and the reason, followed by the chosen attempt's handoff
  body. It is not a group handoff, so it is the task's current handoff, and
  `pickup` and a later `dispatch` start from the chosen commit with no
  change to either.
- With `chosen` null, the task goes to `ready`.
- An `attempt_selected` event with the group, chosen, ranking and reason.

The lead then merges the chosen branch through a pull request from
`task/<ref>-<job id>`, and completes the task as today.

## 6. Same-worker samples

`samples: n` dispatches each listed worker `n` times. The jobs share an
actor and a worker config; each has its own job directory, trajectory
directory and branch.

No per-job seed or temperature. `pi --help` lists `--model` and
`--thinking` and nothing for sampling, and `claude --help` lists neither
(checked 2026-12-14). Variation between samples comes from the inference
server's own sampling. I don't know whether that is enough for useful pairs
from local models at their configured temperature, and I have not checked
whether a pi extension (`--extension`) can set sampling parameters.

Reopen condition: after the first 20 same-worker groups, if more than a
quarter of same-worker pairs have identical diffs, add per-job sampling.
The likely route is the inference gateway (`docs/inference-gateway.md`),
which already receives the job and task as headers and could set a seed
per job.

## 7. Export

`training-export` writes a new file, `groups.jsonl`, one record per group
with a selection, for opted-in projects:

```json
{
  "group": "<id>", "project": "AB", "task": "AB-518",
  "base": {"repo": "<url>", "commit": "<sha>"},
  "prompt": "<text>", "prompt_sha256": "<hex>",
  "prompt_template": {"name": "autobahn-dispatch", "version": "<hex>"},
  "selection": {
    "chosen": "<attempt id>",
    "ranking": [["<id>"], ["<id>"]],
    "reason": "<text>", "selected_by": {"agent": "...", "model": "..."}
  },
  "attempts": [
    {
      "attempt": "<id>", "job": "<id>", "worker": "pi-local",
      "agent": "pi", "model": "<model>", "served_models": [], "model_mismatch": false,
      "outcome": "succeeded", "error": null, "replaced_by": null,
      "commit": "<sha>", "branch": "task/ab-518-<job id>",
      "verdict": "accept", "unsupported_claims": 0,
      "chosen": true, "tier": 0, "excluded": false,
      "trajectory_format": "pi-session-jsonl",
      "system": "...", "tools": [], "messages": [],
      "conversion_skipped": null,
      "diff": "<text>"
    }
  ]
}
```

- `messages`, `system` and `tools` come from the converters `sft.jsonl`
  uses, so pi trajectories (`pi-session-jsonl`) and Claude Code streams
  (`claude-stream-json`) are both handled, with the skip rules in
  "Exporting". A trajectory the converter skips is exported with `messages`
  null and `conversion_skipped` set to the same reason as the manifest's
  `sft:` keys. `--raw-trajectories` adds the stored trajectory text. One
  attempt that fails to convert does not drop the group.
- `tier` is the attempt's index in the ranking, null for a rejected or
  failed attempt.
- `--exclude-model` and the prompt check apply per attempt: an excluded
  attempt is listed with its metadata, without `messages` or `diff`, and
  with `excluded` true.
- The manifest counts groups written and groups skipped by reason (`no
  selection`, `abandoned`).

`dpo_attempts.jsonl`: attempts with a `group_id` leave the existing pass,
which pairs by task, base and `prompt_sha256` and would otherwise pair
replaced and failed attempts (`is_bad` counts any rejected attempt,
`dataset.rs:267-269`). A second pass makes their pairs from the newest
selection: the higher of two attempts in different tiers, or an accepted
attempt against a rejected one that succeeded and is not replaced, is
`chosen`. Ties, replaced attempts and failed attempts form no pair. The
existing requirement that both conversations start with the same system
prompt, user message and tools still applies, so a Claude Code attempt and
a pi attempt never form a pair there. `groups.jsonl` carries those
comparisons for a consumer that builds its own pairs.

For reading without the admin export, the server's MCP gains
`list_groups(project?, task?, state?)` and `get_group(group)`, returning the
group, its jobs, their attempts' ids, outcomes and newest verdicts, and the
newest selection, with no prompt, trajectory or diff. `catch_up` gains the
kinds `group_created`, `group_abandoned` and `attempt_selected`. The web
UI's task page shows the group.

## 8. Migration

The existing `trial-twin` tasks stay as they are, and no tool links them. A
twin and its original are two tasks whose prompts differ in the ref, the
title and the body's first line, and whose attempts have different
`task_id`s, so a link could not make them a group under the rules above and
they could not form pairs in either export file. The label and the title
suffix already identify a pair for the trial's own records. Reopen
condition: if the twin results are needed as `groups.jsonl` records, write a
one-off script that builds them from the twins' attempts by title.

New trial problems use group dispatch once stage 1 ships, and the trial
stops creating twins.

Rollout: the server first, then the clients. An older client ignores
groups: it dispatches single jobs as today, and its `complete` does not
delete group branches. A newer client against an older server fails at
`create_group` before any claim, with the task unchanged.

## Stage 2: concurrent jobs

Build this only if stage 1's wall time is a problem for the trial. The
decision rests on measured group wall times from stage 1. Stage 1's server
schema, selection and export are reused; what changes is leasing, locking
and recovery. The review of the first draft of this design found that a
concurrent design touches every lease-gated call and the recovery
machinery; these are the rules it needs.

Leases. The task gets `lease_group_id`. `group_jobs` holds one row per job:
`job_id`, `group_id`, `worker`, `actor_id`, `state` (`running`,
`succeeded`, `failed`, `canceled`, `lost`), `lease_expires_at` (60
minutes, as `LEASE_MINUTES` in `dispatch.rs:80`), `handoff_id`,
`attempt_id`. The task's `lease_actor_id` is the actor that called
`claim_group`, which must not be any of the group's worker actors.

- Every lease-gated call is refused on a task with `lease_group_id` set,
  for every actor including the holder: `claim_task`, `write_handoff`,
  `release_task` without `force`, `complete_task`, `log_progress` without
  `job`, and `update_task` with a state. `release_task` with `force` by a
  trusted actor ends every running job as `lost`.
- `log_progress(task, note, job)` by the job's actor renews the job's
  lease and sets the task's `lease_expires_at` to the latest live job
  lease.
- `end_job(task, job, outcome, handoff, idempotency_key)` writes the job's
  group handoff and ends its lease. A repeat with the same key returns the
  stored handoff id, so a lost response does not lead to a second handoff.
  It is accepted from the job's actor for a `running` job, and for a `lost`
  job whose group has no selection.
- `reclaim_job(task, job)` by the job's actor revives a `lost` job whose
  group has no selection, for a supervisor whose lease was swept while the
  machine slept (the case S2 and S4 cover for single jobs).
- The sweeper skips tasks with `lease_group_id` in its task pass, sweeps
  job leases in a job pass (`running` to `lost`, event
  `job_lease_expired`), and ends the group lease when no job is `running`.

The lease check. S1's classification from the task's history is rewritten
over job events: own when the job's `job_claimed` event exists, no later
`job_claimed` for the job by another session, no `job_ended` or
`job_lease_expired` for it, and its row's actor is `worker_actor`;
released when its `job_ended` exists (recorded by this job's key); only
swept when the only later event is `job_lease_expired`. Every S13 row that
involves a release gets a group counterpart in the tests.

Locks. Group jobs hold no task lock after `dispatch` returns. `dispatch`
holds `task-<hex>.lock` from the unfinished-job scan until every job's
control directory exists (each in phase `dispatching`, with the group id)
and `claim_group` has returned. After that the server's group lease refuses
a second dispatch, and the scan finds the group's unfinished jobs. A
recovery process of a group job does not take the task lock. Sharing one
lock description across the group's supervisors was considered and
rejected: a recovery process started by a finder takes the lock through a
new description (`supervisor.rs:618-622`) and would wait on the live
siblings, then mark its own lease lost (`supervisor.rs:4738-4760`).

Interrupted dispatch. Control directories are written before
`claim_group`. A retried `dispatch` finds jobs in `dispatching`; their
recovery calls `release_task` with `force` on the group only if
`claim_group` was recorded and no job of the group started, then the retry
goes on as today.

Task state. The task moves when the last job ends: to `review` if any
succeeded, else to `lost_state` of its prior state.

## Implementation tasks

To file in the dispatch workstream, in this order. Each gets its tests in
its acceptance criteria when filed.

1. Server: groups. Migration with `attempt_groups`, `group_selections`,
   `attempts.group_id`, `attempts.replaces_attempt_id`, `handoffs.group_id`;
   `create_group` and `abandon_group`; the `group` field on a claim,
   `release_task` and `write_handoff`; every newest-handoff query skipping
   group handoffs; `complete_task` refused with an `open` group; `get_task`
   showing the group. The design text moves into `docs/design.md`.
2. Server: `select_attempt` with the selection handoff, `attempt_selected`,
   `list_groups`, `get_group`, the `catch_up` kinds.
3. Client: group dispatch. `workers`, `samples`, `base`, `handoff` and
   `group`; one rendered prompt and the hash check; branch
   `task/<ref>-<job id>` from a commit; the next planned job in the resume
   loop; `wait_job` and `job_status` on a group id. Depends on 1.
4. Client: re-run and added jobs (`replaces`). Depends on 3.
5. Client: `select_attempt`, and `complete`'s deletes for group branches.
   Depends on 2 and 3.
6. Export: `groups.jsonl`, group attempts out of the existing
   `dpo_attempts.jsonl` pass and into the selection pass, manifest counts.
   Depends on 2.
7. Web UI: the group on the task page. Depends on 2.
8. Skills: the `delegate` skill's procedure for a group (dispatch, review
   each attempt, select) and the lead skills' handoff fields for groups.
   Depends on 5.

Stage 2 is not filed until the owner decides on it.

## Not decided here

- Whether to build stage 2 at all, and on what measured wall time.
- The branch name: `task/<ref>-<job id>` (shares today's side-branch form)
  or a form that marks a group job.
- Whether `select_attempt` should require every accepted attempt to appear
  in `ranking`, instead of defaulting the rest to one tier.
