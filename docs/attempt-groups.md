# Attempt groups

Status: design (AB-518). Nothing here is implemented. The owner approves it
before the implementation tasks at the end are started. Bare file names are
`dispatch.rs`, `supervisor.rs` and `complete.rs` in
`crates/autobahn-client/src`, and `tasks.rs`, `handoffs.rs` and `training.rs`
in `crates/autobahn-server/src/service`. Section names in quotes are sections
of `docs/design.md`.

An attempt group is several dispatched jobs of one task, started together
from one base commit with one prompt, followed by a recorded choice among
their attempts. A lead running a model trial uses it to compare workers on
the same problem; the training export uses it for preference pairs.

## What happens today

- One task has one lease (`tasks.lease_actor_id`, "Task leases"), and
  `dispatch` refuses a task with a lease or with an unfinished job in the
  state directory (`dispatch.rs`, `dispatch_with` steps 2 to 4).
- A job starts from the latest handoff's commit, else the tip of the
  remote's default branch, and pushes to the handoff's branch, else
  `task/<ref>` (`dispatch.rs`, `prepare`). A second dispatch after the
  first job ends therefore starts from the first job's pushed commit, and
  its prompt carries the first job's handoff.
- The prompt is `render_prompt(reference, task, latest handoff)`, so it
  contains the task's ref and title.
- `dpo_attempts.jsonl` pairs attempts with the same `prompt_sha256` and
  base commit ("Exporting"). Because every job's handoff goes into the next
  job's prompt, no two dispatched jobs share a prompt and the file is empty
  for client-recorded attempts.

A model trial works around this with a twin task per problem: the same body,
the label `trial-twin`, and " (trial twin of X-N)" in the title. The lead
pins the base by claiming each task and releasing it with a handoff whose
code is `{branch: "main", commit: <base>}`. On 2026-12-14 there were 23
such tasks across six projects (`search_tasks label=trial-twin`). The twins
cost a duplicate task per problem, a hand-written pinning handoff (which
also lands in both prompts), labels removed by hand, the result recorded in
a doc outside autobahn, and branch-config warnings from concurrent jobs
(AB-193). A twin's prompt differs from its original's in the ref and title,
so twin attempts can never form a same-prompt pair.

## Overview

```
dispatch(task, workers: [a, b], base?)        lead's client
  -> claim_group on the server                task: in_progress, group lease
  -> one supervisor per job, same base, same prompt
       job a: branch task/<ref>-<job a>        job lease a
       job b: branch task/<ref>-<job b>        job lease b (may queue)
  each supervisor: end_job + attempt upload
last job ends                                  task: review (or prior state)
lead reviews each attempt (review_attempt)
lead calls select_attempt(group, chosen, ranking, reason)
  -> a selection handoff pointing at the chosen commit
  -> branches of the other attempts deleted
lead merges the chosen branch and completes the task as today
```

Only one client in one state directory runs a group's jobs. A group cannot
span machines.

## 1. Leases

Decided in this design: a group lease on the task, held by the dispatching
actor, with one job lease per job under it. The option of no task lease
while a group runs is ruled out: every existing check that keeps a second
actor off a task (`claim_task`, `dispatch`'s lease check, `release_task`
and `complete_task` by a non-holder) reads `tasks.lease_actor_id`, and
leaving it empty would open the task to all of them while jobs push to it.

Server data:

- `tasks.lease_group_id` (new, nullable). When set, `lease_actor_id` is the
  actor that called `claim_group` (the lead's client actor) and
  `lease_expires_at` is the latest of the group's live job leases.
- `group_jobs` (new table), one row per job: `group_id`, `job_id`,
  `worker`, `actor_id` (the worker's actor), `state` (`running`,
  `succeeded`, `failed`, `canceled`, `lost`), `lease_expires_at`,
  `handoff_id`, `attempt_id`, `replaces_job_id`, `started_at`, `ended_at`.

Calls:

| Call | Caller | Effect |
|---|---|---|
| `claim_group(task, group, base, jobs: [{job, worker, actor}])` | the lead's actor, `can_claim` | Refused if the task has a live lease or is proposed, done or canceled. Otherwise the same conditional `UPDATE` as `claim_task`, plus `lease_group_id`; moves the task to `in_progress` and records `in_progress_from` as `claim_task` does; inserts the group and one `running` job row per job, each with a 30-minute lease. Idempotent on `group`: a repeat with the same arguments returns the group. Records `group_claimed`. |
| `log_progress(task, note, job)` | a job's worker actor | Renews that job's lease and sets the task's `lease_expires_at` to the latest live job lease. Without `job`, a worker actor's `log_progress` on a group-leased task is refused. |
| `end_job(task, job, outcome, handoff?)` | the job's worker actor, while its job lease is live or expired but not swept | Writes the job's handoff (below), sets the row's state and ends its lease. If no job of the group is still `running`, ends the group lease (task transitions in section 4). Records `job_ended`. |
| `claim_task`, `release_task`, `complete_task` on a group-leased task | anyone | Refused with "<task> has a running attempt group <id>; cancel its jobs or wait". `release_task` with `force` by a trusted actor stays as the escape hatch, and ends every running job as `lost`. |

The sweeper treats each job lease as it treats a task lease today: an
expired job lease sets the job to `lost` and records `job_lease_expired`.
When that leaves no running job, the group lease ends as in section 4.

Handoffs gain `group_job_id` (nullable). A handoff written by `end_job` has
it set and is not the task's current handoff: `latest_handoff`
(`handoffs.rs`) skips rows with `group_job_id` set. Without this, whichever
job ended last would become the starting point of the next `pickup` or
`dispatch`. `list_handoffs` returns all of them with the job id.

An attempt upload (`record_attempt`, `training.rs`) is accepted from an
actor that holds or held a job in the group, with that job's handoff;
`attempts.group_id` (new, nullable) records the group. The existing check
("only an actor that has claimed the task") is extended to "or has a row in
`group_jobs` for the task".

On the client, the lease check ("The worker's actor and the lease check")
becomes, for a group job: the group row exists, the job's row is `running`,
and its `actor_id` is the job's `worker_actor`. The job's own renewals and
`end_job` replace `release_task` in `finish`, in the recovery paths and in
the queue's "leaving the queue" check.

## 2. Dispatch shape

autobahn-client's `dispatch` gains three optional arguments. Called with
`worker` and none of them, it is unchanged.

```
dispatch(task, workers: ["claude", "pi-local"], base?: "<sha>", repo_path?)
dispatch(task, workers: ["pi-local"], samples: 3, base?: "<sha>")
dispatch(task, group: "<group id>", workers: ["pi-local"], replaces?: "<job id>")
```

- `workers` with two or more entries, or one entry with `samples` of two
  or more, makes a group. `worker` and `workers` together, or `workers`
  with one entry and no `samples`, are refused ("use worker").
- `samples: n` repeats each listed worker `n` times (section 6).
- `base` is a commit id. It must resolve to a commit reachable from a
  branch on the task's remote after a fetch (the check `pickup` makes for
  a handoff's commit). Without it, the base is chosen as today (the latest
  handoff's commit, else the tip of the remote's default branch) and
  resolved to a full commit id once, before any job starts. No branch is
  pinned, so the failure of pinning a branch the remote does not have
  cannot happen.
- `group` with `workers` adds jobs to an existing group (section 4).

The result:

```json
{
  "group": "<group id>",
  "task": "AB-518",
  "base": {"repo": "<url>", "commit": "<sha>"},
  "jobs": [
    {"id": "<job id>", "worker": "claude", "branch": "task/ab-518-<job id>", "phase": "running"},
    {"id": "<job id>", "worker": "pi-local", "branch": "task/ab-518-<job id>", "phase": "queued",
     "queue": {"position": 1, "ahead": [], "slots": 1, "running": ["<id>"]}}
  ]
}
```

The group id has the job id's form (`dispatch.rs`, `new_job_id`) and is
chosen by the client, so a repeated `dispatch` after an interrupted one
finds the group by it ("Interrupted tool calls").

Order of work in `dispatch`:

1. Every check that refuses a single dispatch runs for every worker before
   anything is claimed: policy, token, environment, gateway, `whoami`. One
   refusal refuses the group with the task unchanged.
2. The task lock (`task-<hex>.lock`, subsection 5 of "Job supervisors") is
   taken once and the unfinished-job scan runs once, as today.
3. `claim_group` with the lead's token, listing every job.
4. The prompt is rendered once from the task and the latest handoff as read
   at the claim, and its sha256 stored on the group (`attempt_groups.
   prompt_sha256`, with the handoff's id as `handoff_id`). Every job gets
   that prompt text.
5. One supervisor per job, started as today. Each inherits a duplicate of
   the one task-lock descriptor. A `flock` lock belongs to the open file
   description, so the lock is held until the last supervisor of the group
   closes it, and a second dispatch in the state directory is refused for
   the whole group's life without a group-level process.

`max_jobs`: every job counts against its worker's cap, and a group's jobs
queue with everyone else's, first in, first out by ticket (subsection 4).
Two samples of a worker with `max_jobs = 1` run one after the other. A
queued job renews its job lease while queued, as a queued job renews the
task lease today, so the group stays `in_progress` until its last job ends,
however long the queue. `dispatch` returns when every job is queued or
started. A job whose start fails (a failed `git worktree add`, an exec
error) ends `failed` through `end_job`; the other jobs go on.

`wait_job` and `job_status` accept a group id and return the group: its
base, its state and every job's view. `wait_job` on a group waits until
every job is `done`. `cancel_job` on a group id cancels every unfinished
job; on a job id it cancels that job only, and the job ends `canceled`.

Refused for a group: a task whose prompt template is the experiment
template (`prompt_template_name`). Park and resume ("Experiments")
re-dispatches one job per task; extending it to groups is not needed for a
model trial. Reopen when a trial wants to compare experiment workers.

## 3. Branches

Every group job's local and remote branch is `task/<ref>-<job id>`, created
at the group's base. A group job never pushes to `task/<ref>` or to the
handoff's branch. Job ids are unique, so two jobs of one task never collide,
and every push is a new branch, so `choose_push`'s `Replace` and `Side`
plans (`dispatch.rs`) do not arise. The job-branch record rule ("Shared
repository state") already matches `<merge branch>-<job id>`.

The base is a commit, not a branch: the worktree is `git worktree add -b
task/<ref>-<job id> <base>`, and the branch's upstream is set to the same
name on the task's remote. The push-target and push-config checks run as
today.

Concurrent jobs in one repository produce the branch-config warnings AB-193
describes, once per pair of overlapping jobs. AB-193 should land before or
with group dispatch, or every group's jobs report each other.

What gets deleted:

- `select_attempt` in autobahn-client (section 5) deletes, for every
  attempt of the group that is not chosen, its remote branch with `git push
  --force-with-lease=<branch>:<attempt's commit> --delete`, its local
  branch, and its job worktree when clean. A branch moved since the attempt
  was recorded is kept and named in a warning. `keep_branches: true` skips
  this, for a lead who wants a rejected attempt's code beyond its stored
  diff. A project that is not opted in to training stores no diff, so
  after the delete a not-chosen attempt's code is only in the remote's
  unreachable objects.
- `complete` deletes, in addition to what it deletes today, the remote
  branch `task/<ref>-<job id>` of the chosen attempt when its work is in
  the default branch (the same three tests as for `task/<ref>`), and repeats
  the not-chosen deletes above for a call interrupted after the selection.
  Local `task/<ref>-*` branches are already covered.

## 4. Task state

The task moves when the last job of the group ends, not when the first does.
A reviewer who starts on the first attempt while another runs would have to
claim the task, which the group lease refuses, and would compare attempts
before all of them exist.

| From | Event | To |
|---|---|---|
| `backlog`, `ready`, `review` | `claim_group` | `in_progress`, `in_progress_from` recorded |
| `in_progress` (group) | a job ends, others still running | unchanged |
| `in_progress` (group) | last job ends, at least one `succeeded` | `review`; group `finished` |
| `in_progress` (group) | last job ends, none `succeeded` | `in_progress_from` (as a failed single job returns it today); group `finished` |
| `review`, group `finished` | `dispatch` with `group` (a re-run) | `in_progress` under the group lease, `in_progress_from` = `review` |
| `review` | `select_attempt` with a chosen attempt | unchanged; group `decided` |
| `review` | `select_attempt` with no chosen attempt | `ready`; group `decided` |
| `in_progress` (group) | `release_task` with `force` | the given state; running jobs `lost`; group `finished` |

A `succeeded` job is one whose supervisor's `finish` succeeded, as for the
attempt's outcome today ("Recording an attempt").

Re-running a job. A job that failed for a reason outside the worker (a
gateway outage, a full disk, a lost lease) is re-run with
`dispatch(task, group, workers: [w], replaces: <job id>)`:

- Allowed while the group is not `decided`, the task is not leased by
  anyone other than the group, and the replaced job ended `failed`,
  `canceled` or `lost`.
- The new job starts from the group's base, renders the prompt from the
  current task and the group's `handoff_id`, and refuses if its sha256
  differs from the group's (the task's text changed since the group
  started). The attempts must share a prompt for the comparison and the
  pairs to mean anything.
- The replaced job's attempt is kept, with `replaced_by` set. It is still
  listed and can still be reviewed; the export leaves it out of pairs
  (section 7).
- `group` without `replaces` adds a job to the group the same way, for
  another sample.

Whether a failure was the infrastructure's is the lead's judgement; the
server records only that the lead replaced the job.

## 5. Choosing

A new call, `select_attempt`, on the server and in autobahn-client. It is
separate from `review_attempt` because a review judges one attempt and a
selection compares the group's attempts.

```
select_attempt(
  group,
  chosen: "<attempt id>" | null,
  ranking?: [["<attempt id>"], ["<attempt id>", "<attempt id>"]],
  reason: "<text>",
  agent, model,
  keep_branches?: false      # client only
)
```

Rules, checked by the server:

- The group is `finished` (no running job).
- Every attempt of the group that `succeeded` and is not replaced has at
  least one review. Failed attempts need none.
- `chosen`, when set, is an attempt of the group whose newest review is
  `accept`. `null` means none is to go forward; it is allowed when no
  attempt is accepted, and when the lead decides against all accepted ones
  (the reason says why).
- `ranking` is an ordered list of tiers of accepted attempts, best first.
  `chosen` must be in the first tier. A first tier with more than one
  attempt is a tie: the lead found them equally good and `chosen` is the
  one that goes forward for another reason (the reason says which). Without
  `ranking`, the default is `[[chosen], [every other accepted attempt]]`.
  Rejected attempts rank below every accepted one and are not listed.
- `reason` is required, at most 4 KiB.
- The caller is not a worker actor of the group and has `can_accept`, so a
  worker cannot select its own attempt.

Effects:

- A row in `group_selections` (new): group, actor, agent, model, chosen,
  ranking, reason, time. A later `select_attempt` on the same group records
  a new row and the newest one counts, as for reviews, until the task is
  `done` or `canceled`.
- With a chosen attempt, a task handoff written by the selecting actor:
  its code is the chosen attempt's `{repo, branch, commit}`, its body is
  the chosen attempt's handoff body under a first line naming the group,
  the chosen attempt and the reason. This is the task's current handoff, so
  `pickup` and a later `dispatch` start from the chosen commit with no
  change to either.
- An `attempt_selected` event with the group, chosen, ranking and reason,
  so the task's history shows the decision.
- In autobahn-client, the branch deletes in section 3.

The lead then merges the chosen branch (a pull request from
`task/<ref>-<job id>`) and completes the task as today.

## 6. Same-worker samples

`samples: n` dispatches each listed worker `n` times. The jobs share an
actor; job leases are keyed by job id, so nothing else changes. Each job
has its own job directory, trajectory directory and branch.

No per-job seed or temperature. Neither CLI the workers run offers one:
`pi --help` lists `--model` and `--thinking` and nothing for sampling, and
`claude --help` lists neither (checked 2026-12-14). The variation between
samples comes from the inference server's own sampling. I don't know
whether that is enough for useful pairs from local models at their
configured temperature.

Reopen condition: after the first 20 same-worker groups, if more than a
quarter of same-worker pairs have identical diffs, add per-job sampling.
The route would be the inference gateway (`docs/inference-gateway.md`),
which already receives the task ref as a header and could set a seed per
job, not the agent CLIs.

## 7. Export

`training-export` writes a new file, `groups.jsonl`, one record per group
whose newest selection exists, for opted-in projects:

```json
{
  "group": "<id>", "project": "AB", "task": "AB-518",
  "base": {"repo": "<url>", "commit": "<sha>"},
  "prompt": "<text>", "prompt_sha256": "<hex>",
  "prompt_template": {"name": "autobahn-dispatch", "version": "<hex>"},
  "selection": {
    "chosen": "<attempt id>" | null,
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
      "chosen": true, "tier": 0,
      "trajectory_format": "pi-session-jsonl",
      "system": "...", "tools": [...], "messages": [...],
      "conversion_skipped": null,
      "diff": "<text>"
    }
  ]
}
```

- `messages`, `system` and `tools` come from the converters `sft.jsonl`
  uses, so pi trajectories (`pi-session-jsonl`) and Claude Code streams
  (`claude-stream-json`) are both handled, with the skip rules in
  "Exporting". A trajectory the converter skips is exported with
  `messages: null` and `conversion_skipped` set to the same `<why>` as the
  manifest's `sft:` keys; `--raw-trajectories` adds the stored trajectory
  text. The group is kept when one attempt fails to convert, so a consumer
  still sees the verdict and the choice.
- `tier` is the attempt's index in the ranking; null for a rejected or
  failed attempt.
- `--exclude-model` and the prompt check apply per attempt: an excluded
  attempt is listed with its metadata and without `messages` or `diff`,
  marked `excluded: true`.
- The manifest counts groups written and groups skipped by reason (`no
  selection`, `project not opted in`).

`dpo_attempts.jsonl` gains pairs from groups: for each pair of attempts in
different ranking tiers (or an accepted attempt against a rejected one),
the higher one is `chosen`. Ties, replaced attempts and failed attempts
form no pair. The existing requirement that both conversations start with
the same system prompt, user message and tools still applies, so a Claude
Code attempt and a pi attempt never form a pair there; `groups.jsonl`
carries those comparisons for a consumer that builds its own pairs. The
existing pairing by `prompt_sha256` alone is unchanged.

For reading without the admin export, the server's MCP gains
`list_groups(project?, task?, state?)` and `get_group(group)`, returning the
group, its jobs, their attempts' ids, outcomes and newest verdicts, and the
newest selection, with no prompt, trajectory or diff. The web UI's task page
shows the same.

## 8. Migration

The existing `trial-twin` tasks stay as they are, and no tool links them.
A twin and its original are two tasks, with different refs and titles in
their prompts and different `task_id`s on their attempts, so a link could
not make them a group under the rules above (one task, one prompt), and
they could not form pairs in either export file. The label and the title
suffix already identify a pair for the trial's own records. Reopen
condition: a consumer that wants the twin results as `groups.jsonl` records
can build them from the twins' attempts by title; if that is needed for
more than the existing twins, write that script then.

New trial tasks use group dispatch once it ships, and the trial stops
creating twins.

## Implementation tasks

To file in the dispatch workstream, in this order. Each lists its tests in
its acceptance criteria when filed.

1. Server: groups and job leases. Migration with `attempt_groups`,
   `group_jobs`, `group_selections`, `tasks.lease_group_id`,
   `handoffs.group_job_id`, `attempts.group_id`; `claim_group`,
   `log_progress` with `job`, `end_job`; the sweeper for job leases; the
   refusals on a group-leased task; `latest_handoff` skipping group
   handoffs; `record_attempt` accepting group workers; `get_task` showing
   the group. Design text moves into `docs/design.md` ("Task leases").
2. Server: `select_attempt`, the selection handoff, `attempt_selected`,
   `list_groups` and `get_group`.
3. Client: group dispatch. `workers`, `samples` and `base`; one claim;
   one rendered prompt; the shared task-lock descriptor; branch
   `task/<ref>-<job id>` from a commit; `end_job` in `finish`, the queue
   check and recovery; the group lease check; `wait_job`, `job_status` and
   `cancel_job` on a group id. Depends on 1. AB-193 lands first.
4. Client: re-run and added jobs (`group`, `replaces`) with the prompt-hash
   check. Depends on 3.
5. Client: `select_attempt` with the branch deletes, and `complete`'s
   deletes for group branches. Depends on 2 and 3.
6. Export: `groups.jsonl`, group pairs in `dpo_attempts.jsonl`, manifest
   counts. Depends on 2.
7. Web UI: the group on the task page. Depends on 2.
8. Skills: the `delegate` skill's procedure for a group (dispatch, review
   each attempt, select) and the lead skills' handoff fields for groups.
   Depends on 5.

## Not decided here

- Whether `select_attempt` with a chosen attempt should require every
  accepted attempt to appear in `ranking`, rather than defaulting the rest
  to one tier. The default keeps a two-worker trial to one argument.
- Whether a group may span state directories or machines. Nothing in the
  trial needs it; it would need the task lock replaced by the server's
  group lease alone.
