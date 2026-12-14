# Attempt groups

Status: design (AB-518), approved by the owner on 2026-12-14 (see "Owner
decisions"). Nothing here is implemented yet. Bare file names are
`dispatch.rs`, `supervisor.rs` and `complete.rs` in
`crates/autobahn-client/src`, `tasks.rs`, `handoffs.rs`, `training.rs` and
`attention.rs` in `crates/autobahn-server/src/service`, and `dataset.rs` in
`crates/autobahn-server/src`, and `mcp.rs` is the server's
`crates/autobahn-server/src/mcp.rs`; the client's `mcp.rs` is named with
its full path. Section names in quotes are sections of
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
recommendation is to build stage 1. Whether to build stage 2 is the
owner's decision, made from the twin pairs' task events ("Success
criterion and non-goals") and revisited with stage 1's measured group wall
times.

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
`list_groups` returns one group with a selection per problem in the round.
`groups.jsonl` has the same records only for projects opted in to
training; for the others the criterion rests on `list_groups`.

Stage 1 runs a group's jobs in sequence. A group's wall time is the sum of
its jobs' times, each including prepare, queue and finish as well as the
worker run, plus a gap of up to one resume interval between jobs: the
resume pass starts the next slot and runs every `interval_minutes`, default
5 (`config.rs:297`). The input to the owner's decision on stage 2 ("Owner
questions") can be computed from the server's task events before
anything is built. A dispatched job's span runs from its `task_claimed`
event, whose `agent.session_id` is the job id (dispatch claims before
`prepare` and the queue, `dispatch.rs:1028-1046`; the event is recorded at
`tasks.rs:645-654`), to the first of these after its last claim: a
`task_released` or `handoff_written` by the job's actor, a
`lease_expired` (the sweeper records it with no actor,
`tasks.rs:910-917`), a `task_completed`, or a `task_claimed` or
`lease_renewed` whose `agent.session_id` is missing or is not the job id
(a same-actor claim of a live lease records `lease_renewed`,
`tasks.rs:640-652`). A `lease_expired` followed by a `task_claimed` with
the same session id does not end the span: from 9504eb3 the supervisor,
and a recovery finishing a dead supervisor's job, re-claim a swept lease
with the job id (`lease.rs:392-394`, `476`). Before 9504eb3 no client
re-claimed with the job id, so earlier spans have one claim. A span that
contains a `lease_expired`, or ends at one, is listed apart with the time
from the sweep to the re-claim: in that time the job may not have run
(a dead supervisor or a sleeping machine), or may have run unrecorded (a
worker that kept running after the sweep, before 9504eb3).
Dispatch's claims carry the job id as `session_id` from f0bd421
(2026-12-02) on; a twin job claimed before that has no session id and is
listed apart.
`events.at` timestamps every event, and `get_task` with detail `full`
returns them. The attempt record is not used: `attempts` has `created_at`
and `duration_ms` and no start time
(`crates/autobahn-server/migrations/0003_training.sql`), `duration_ms` is
the worker run only (`supervisor.rs:3695`), and `created_at` is late for an
attempt uploaded from `attempt.pending.json`. For each twin pair, with job
spans `a` and `b` and `G` the full resume interval (5 minutes by default,
the most the gap can be):

- the stage 1 estimate: `a + b + G`;
- the stage 2 estimate: `max(a, b)`;
- the time stage 2 saves: the difference, `min(a, b) + G`.

The saving is an upper bound. It holds only when the two jobs run at once
at the speed they ran alone. Two jobs of one worker run at once only if
the worker's `max_jobs` is unset or at least 2 ("At most this many jobs of
this worker run at once on this machine", `config.rs:521-526`), and two
workers on one local inference engine run slower together than their solo
spans show.

A pair counts when its two jobs ran on one machine (groups do not span
machines, non-goals) on workers that could run at once there and do not
share a local engine: different workers, or one worker whose `max_jobs`
is unset or at least 2. `max_jobs` counts per state directory
(`config.rs:522`) and no record names the state directory a job ran from,
so a pair from two state directories on one machine, each with
`max_jobs` 1, is excluded although it could run at once. A group of three
or more jobs counts when every pair of its jobs counts. For a twin pair, `a` and `b` are the first
dispatched job of each task; later dispatches of either task are listed
apart.

Where the inputs come from:

- the span, the machine and the worker: the job's `task_claimed` event,
  whose `agent` holds `agent`, `model`, `session_id` and `machine`
  (`dispatch.rs:1029-1034`). Two jobs are on the same worker when their
  claims have the same `agent` and `model`. The worker's name
  (`attempts.worker`) is not used: it is reached only through
  `attempts.job_id`, which migration 0017
  (`crates/autobahn-server/migrations/0017_attempt_job_and_served_models.sql`)
  added and which is null on the twin attempts sampled on 2026-12-14, and
  a handoff's `agent.session_id` holds the job id only from 9504eb3 on
  (`supervisor.rs:1511`). A claim with no `model` or no `machine`
  (`machine` is unset when the hostname cannot be read) is listed apart;
- `max_jobs`: client.toml as it is now. No record of an earlier
  client.toml exists. When several entries share the pair's agent and
  model, the smallest of their `max_jobs` is used (unset counts as
  unlimited and 0 as 1, as `config.rs:521-526` says), so a merged entry can
  only exclude a pair that could have run at once. A same-worker pair
  whose agent and model match no current entry is listed apart;
- the engine: no autobahn record names it. `WorkerConfig` has no engine
  field (`config.rs:473-576`), and a `gateway = true` worker sends its
  requests to the inference gateway (`config.rs:527-535`), which picks
  it. The lead states which engine each worker used and lists that
  mapping, with the client.toml used, beside the median. The claim's
  `agent.model` names the model and, for pi, the provider, which the
  lead can check the mapping against. `served_models` also came with
  migration 0017 and is null on older attempts.

The median is taken over the pairs that count and did not overlap, with
the number of pairs it rests on. The pairs left out and the pairs whose
spans overlapped (their spans already include any slowdown from running
together) are counted and listed beside it. I have not checked which twin
pairs overlapped, ran on two machines or shared an engine. For a stage 1
group, measured values replace the estimate: the saving is the group's
span (first slot claim to last slot end) minus its longest job span.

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
| Stage 1: sequential jobs under the ordinary lease | Group and slot records, group handoffs, claim and `done` refusals while a group is open, a client group file and a resume-loop pass, `select_attempt`, an export file | Chosen first. Wall time is the sum of the jobs. |
| Stage 2: concurrent jobs under job leases | New lease kind, every lease-gated call, recovery's lease check, the sweeper | Designed below; built if the owner decides stage 1's wall time or its order effects are a problem ("Owner questions"). |
| Replay tasks offline, as `docs/journal/2026-12-02-inkling-vs-qwen-pi-local.md` did on SystemsLab | A replay harness | Gives comparisons without attempts on the live task or their reviews; the trial merges the winner's code. |

The choices that are hard to reverse are the server schema (section 1),
the MCP calls `select_attempt`, `list_groups` and `get_group` and the new
`dispatch` arguments (sections 2 and 5), the branch name (section 3), and
the `groups.jsonl` format (section 7). Each is named in its section.

## Overview (stage 1)

```
dispatch(task, workers: [a, b], base?, handoff?)     lead's client
  -> create_group on the server: base, prompt hash, planned workers
  -> job a dispatched as today, from the group's base and prompt
       branch task/<ref>-<group>-<job a>; its handoff is a group handoff
  job a ends: task to review (or back to its prior state)
  -> job b dispatched by the client's group loop, same base, same prompt
       branch task/<ref>-<group>-<job b>
  job b ends: task to review; group finished
lead reviews each attempt (review_attempt)
lead calls select_attempt(group, chosen, ranking, reason)
  -> a selection handoff pointing at the chosen commit
lead merges the chosen branch; complete deletes the other attempts' branches
```

## 1. Leases

Stage 1 adds no lease. Each job claims the task with its worker's token,
holds the ordinary task lease, renews it and releases it, as a single job
does. The recovery design (S1 to S13 of "Stage 2: recovery that finishes
jobs") applies to each job with one change: a re-claim of a lapsed lease
(`Secure::claim`, `lease.rs:389-410`, used by S2 and S4) sends the job's
group id and group slot, which the job's `state.json` records as `group`
and `group_slot`, and the server accepts it as a re-claim of the job's own
slot (below). `state.json` already has a `slot` field
(`jobfiles.rs:207`): the job's `max_jobs` slot, which the queue reads
(`supervisor.rs:2090`). The group slot gets its own name so the two are
not confused. In this document "slot" alone means a group slot.

That holds only if no new event lands on the task while a job holds its
lease. The client's lease check reads every task event after the job's
claim and treats any kind outside claims, renewals, `progress`,
`lease_expired`, `attempt_recorded` and `attempt_reviewed` as the lease
being lost (`lease.rs`, `allowed`). So every group call that records a task
event (`create_group`, `add_group_jobs`, `select_attempt`) is refused while
`tasks.lease_actor_id` is set, so a lease that lapsed and has not been
swept is treated as held. After a sweep, a job that wakes treats any group
event as a lost lease, as it treats any other event today.
`abandon_group` on an `open` group whose task's `lease_actor_id` is set
records no event until the lease ends, and on a `finished` group it is
refused while the lease is set (section 2, "Canceling a group"). The slot a job
fills is recorded in its claim event's data, not in an event of its own.

### Server records

- `attempt_groups`: `id` (chosen by the client: `g` followed by the job
  id's form, so `wait_job` and `job_status` can tell a group id from a job
  id),
  `task_id`, `created_by`, `created_at`, `repo`, `base_commit`,
  `handoff_id` (the handoff the prompt carries, or null), `prompt_sha256`,
  `task_text_sha256` (of the title, body and acceptance criteria at
  creation), `state` (`open`, `abandoning`, `finished`, `abandoned`),
  `abandon_reason`.
- `group_jobs`: one row per planned job: `group_id`, `slot` (0, 1, ...),
  `worker`, `job_id` (null until claimed), `claimed_at`, `replaces_job_id`,
  `start_failures`, `state` (`planned`, `claimed`, `ended`, `canceled`,
  `replaced`).
- `group_selections`: `id`, `group_id`, `actor_id`, `agent`, `model`,
  `chosen_attempt_id` (nullable), `ranking` (JSON), `reason`,
  `handoff_id` (the selection handoff), `created_at`.
- `attempts.group_id` (nullable).
- `attempts.sibling_refs` (JSON list of `{job, sources}`, null when the
  search did not run, which includes every attempt outside a group): sent
  by the client with the attempt (section 3) and kept whether or not the
  project is opted in to training.
- `handoffs.group_id` (nullable). A handoff with it set is a group handoff.

`claim_task` takes optional `group` and `slot`, which require
`agent.session_id` (the job id). The claim is accepted when the slot is
`planned`, and sets the slot's `job_id` to the session id and its state to
`claimed` in the same transaction, so two clients cannot fill one slot. A
first claim of a slot is refused while `tasks.lease_actor_id` is set,
whether the lease is live or lapsed and not yet swept, and even when it is
the caller's own: `claim_task`'s update accepts the holder's renewal and
takes over a lapsed lease (`tasks.rs:620-626`), so without this a second
sample of the same worker actor could claim while the first job runs, and
a claim could take over a lapsed lease without the transaction that
applies a pending abandon (below). A first claim is also refused
while another slot of the same group is `claimed`, and while the group is
not `open` (`abandoning` included). The client's resume pass checks the
same condition before it dispatches, but a second client of the same
profile, or a lead's `dispatch(task, group)`, does not go through that
pass, so the server enforces it. A claim is also accepted
when the slot is `claimed`, its `job_id` equals the session id and the
group is `open` or `abandoning`: that is the job re-claiming its own lapsed
lease, which lets a job of a group being canceled finish and upload its
attempt. Without
`group`, `claim_task` is refused while the task has an `open` or
`abandoning` group (section 4).

The group of a handoff or an attempt comes from the job id, not from an
argument. A handoff whose `agent.session_id` is the `job_id` of a slot
(every supervisor handoff sets it, `supervisor.rs:1511`) is stored with
that slot's group; an attempt is matched the same way by its `job_id`.
Matching by job id keeps two samples of one worker actor apart, which
matching by actor would not (`last_claimant_without_successor`,
`handoffs.rs:220-236`, matches by actor). A release with no handoff
carries no session id today (`mcp.rs:378-389`), so `release_task` gains an
optional `job` (the job id), sent on every release by a supervisor or by
dispatch, and the server matches the slot on it. A release with
neither field, from a client that omits them, is attributed to the
session of the releasing holder's newest `task_claimed`. That is the job's
own claim: a re-claim after expiry records `task_claimed` with the job id
(`tasks.rs:640-652`, `lease.rs:392-394`); the supervisor's checked
releases refuse once another session has claimed (`release_checked_r`,
`supervisor.rs:1355-1379`); and dispatch's unchecked releases
(`dispatch.rs:1052-1070`, `1390-1395`) run before dispatch returns, while
the job's claim is the newest. A handoff-less release is never kept in
`release.pending.json`, which always carries a handoff.

Only a release by the holder moves a slot. The holder is the actor
`release_task` already compares with the lease (`mine`, `tasks.rs:747`). A
`release_task` with `force` by another actor, an `update_task` state
change and a lease sweep change no slot: the slot stays `claimed` until
the job's own handoff or attempt ends it, or the lead replaces it once the
task's `lease_actor_id` is null. Otherwise a lead's forced release during a job
would send the slot back to `planned`, the job's later attempt would match
no slot, and the worker would be run again. A job whose lease a lead
forced away detects the loss and writes its side-path handoff with its job
id (`supervisor.rs:4024`), which ends the slot. `forced_over`
(`tasks.rs:784`) does not identify a forced release: it is also empty for
a forced release of a task with no lease.

`release_task` gains two optional fields: `job`, the job id, sent by every
client release (above), and `job_outcome`, sent only by the paths that
release before a worker ran:

- `canceled`: a cancel by `cancel_job` while queued
  (`supervisor.rs:2036-2058`) or before the spawn, which ends in
  `failed_start` with `End::Canceled` (`supervisor.rs:2454-2456`);
- `not_started`: `failed_start` (`supervisor.rs:2410-2425`) for any other
  end, a signal stop before the worker started (`supervisor.rs:3466-3476`,
  reached from the signal race at `supervisor.rs:1937` and `1958`), a
  supervisor that did not start (`dispatch.rs:1390-1395`), `release_prior`
  after a failed `prepare` (`dispatch.rs:1050-1070`), recovery of a job in
  `dispatching`, `queued` or `starting` (`supervisor.rs:4915-4950`),
  recovery of a job in `stopping` whose worker never started
  (`supervisor.rs:4952-4970`), and a cancel written by dispatch itself when
  the supervisor did not report a start in time (`dispatch.rs:1423-1425`).
  Today that cancel writes the same `CANCEL_FILE` as `cancel_job`
  (`dispatch.rs:1424` and `1624`), so the supervisor cannot tell them
  apart. The proposed change: dispatch's start-timeout cancel writes a
  file of its own name, which the supervisor treats as a cancel and
  reports as `not_started`; only `CANCEL_FILE` gives `canceled`. For a
  single job both files end the job as `End::Canceled`, as the one file
  does today.

A release by the holder with no handoff and no `job_outcome` is taken as
`not_started`. Only a newer client makes group jobs, and an older client
does not act on a job whose `state.json` has a newer schema (below), with
one exception: an older client's retried dispatch settles an interrupted
dispatch through `settle_interrupted_dispatch` (`dispatch.rs:929-931`,
`1269-1300`), which recovers a job in `dispatching` with no schema check.
Its recovery releases without `job_outcome` and rewrites `state.json`
without `group` and `group_slot` (`State` keeps no unknown fields). The
default covers that release: the slot returns to `planned` with a start
failure. If the older recovery re-claims a lapsed lease, the claim has no
`group` and is refused, and the slot stays `claimed` until the lead
replaces it. None of these paths uploads an attempt.

The new `state.json` fields (`group`, `group_slot`) need a schema value an
older client rejects. Today `jobfiles::SCHEMA` (2, `jobfiles.rs:26`) is
one constant: `State::new` writes it into every job (`jobfiles.rs:360`),
and `upgrade_schema` (`jobfiles.rs:402-409`), which both recovery entry
points call (`supervisor.rs:633`, `4649`), raises any older schema to it
and sets `stage1_owned`. A plain bump to 3 would therefore change single
jobs too: every new single job would be invisible to an older client, and
a schema-2 single job recovered by the newer binary would be marked
`stage1_owned`, which changes its lease classification. The proposed
change instead:

- `SCHEMA` becomes 3, so every `> SCHEMA` check accepts 3;
- `State::new` writes 3 only for a job with a group, and 2 for a single
  job, so single jobs keep today's files;
- `upgrade_schema` changes only a schema-1 file (to 2, setting
  `stage1_owned`), and leaves 2 and 3 alone;
- the test `state_files_from_other_versions_parse` (`jobfiles.rs:949-964`),
  which uses schema 3 as its newer-than-this-client fixture, moves to 4.

An older client or supervisor sharing the state directory then ignores
group jobs only. It refuses a dispatch on a task with an unfinished group
job (`dispatch.rs:943`, "already has a job on this machine"), does not
recover one (`dispatch.rs:1477`; its queue's recovery,
`supervisor.rs:2107`, waits; its dead-job finder, `supervisor.rs:2224`,
skips it), and refuses to cancel or extend one (`dispatch.rs:1617`,
`1642`); its job-directory sweep keeps it (`gc.rs:1222`). The exception is
the settling of an interrupted dispatch, above. Implementation task 3
tests that a schema-2 single job recovered by the newer binary keeps
`stage1_owned` false, and the older client's settling of a group job in
`dispatching`.

`write_handoff` and `release.pending.json` (`PendingRelease`) need no new
field. `record_attempt` gains `sibling_refs` (section 3), which
`attempt.pending.json` carries with the rest of the attempt.

Slot transitions:

| From | Event | To |
|---|---|---|
| `planned` | `claim_task(group, slot)` | `claimed`, `job_id` set |
| `claimed`, group `open` or `abandoning` | `claim_task(group, slot)` with the same session id | `claimed` (re-claim; `claimed_at` unchanged; a pending abandon is not applied) |
| `claimed` | a handoff from the job (`release_task` or `write_handoff`) | `ended` |
| `claimed` | a release by the holder with `job_outcome` `canceled` | `canceled` (not re-run by the resume pass) |
| `claimed` | a release by the holder with `job_outcome` `not_started` | `planned`, `job_id` cleared, `start_failures` incremented |
| `claimed` | a forced release by another actor, an `update_task` state change, or a lease sweep | `claimed` (unchanged) |
| `claimed` | the job's attempt uploaded with no handoff recorded | `ended` |
| `claimed`, `lease_actor_id` null | `add_group_jobs(replaces: <job id>)` | `replaced` (covers a dead supervisor whose lease was swept and never recovered, and a release that got no response and was not kept; the sweeper writes no handoff) |
| `ended` or `canceled` | `add_group_jobs(replaces: <job id>)` | `replaced` |
| `planned` | `abandon_group` (applied at once, or when an `abandoning` group becomes `abandoned`) | removed |

A group handoff is never the task's current handoff. Each query that picks
the newest handoff skips it: `latest_handoff` (`handoffs.rs:310`),
attention's open-questions query (`attention.rs:388-394`) and the web UI's
task page. Without this, the next job of the group would start from the
previous job's commit and carry its handoff in its prompt. The sweeper's
`handoff_since_claim` (`tasks.rs:877-886`) is an event check of whether the
holder wrote any handoff since its claim, and keeps counting group
handoffs. `list_handoffs` returns group handoffs with their group id.

### Calls added

| Call | Caller | Effect |
|---|---|---|
| `create_group(task, group, repo, base_commit, handoff_id, prompt_sha256, task_text_sha256, workers)` | a trusted actor with `can_claim` | Refused for a proposed, done or canceled task, an experiment task, a task whose `lease_actor_id` is set (live or lapsed and not yet swept), or a task with another `open` or `abandoning` group. Creates the group and one `planned` slot per worker. Idempotent on `group`: a known group id is answered before any other check, and a repeat with the same arguments returns the group and records no event. The first call records `group_created`. |
| `abandon_group(group, reason)` | the creator or a trusted actor | On a `finished` group with no selection: with `lease_actor_id` null, `finished` to `abandoned` and `group_abandoned` recorded; with it set, refused: the lease may be a `pickup` or a single dispatch (allowed once the group is `finished`), or a group job whose slot ended by its attempt upload while its release has not reached the server, and the event would end that holder's lease check. Refused on a group with a selection. With the task's `lease_actor_id` null: `open` to `abandoned`, `planned` slots dropped, `group_abandoned` recorded. With it set (a live lease, or a lapsed one not yet swept): `open` to `abandoning` with the reason stored on the group row and no task event; the server then refuses every first slot claim and `add_group_jobs`, and applies the abandon (state, dropped slots, `group_abandoned`) in every transaction that clears the task's lease (below). A repeat on an `abandoning` group whose task's `lease_actor_id` is null applies it; otherwise idempotent on an `abandoning` or `abandoned` group. |
| `add_group_jobs(group, request, workers, replaces?)` | the creator or a trusted actor | Adds `planned` slots (section 4). Refused while the task's `lease_actor_id` is set, once the group has a selection, on an `abandoning` or `abandoned` group, and on a `finished` group while the task has another `open` or `abandoning` group. `request` is an id the client writes to the group file before the call. A known `request` is answered before any other check: a repeat with the same arguments returns the slots it added and records no event, so a call that got no response can be sent again without adding slots twice; a repeat with other arguments is refused. |

At most one group per task is `open` or `abandoning` at a time.

`create_group`, `add_group_jobs` and a first slot claim test whether
`tasks.lease_actor_id` is set, not whether the lease is live, so a lapsed
lease the sweeper has not yet cleared refuses them too. The sweeper runs
every 60 s (`crates/autobahn-server/src/main.rs:318`), so such a refusal
lasts at most a minute; the resume pass retries at its next interval, and
a lead repeats the dispatch. A job's re-claim of its own slot is not a
first claim and is not affected.

A pending abandon is applied by every transaction that sets
`tasks.lease_actor_id` to null, so an `abandoning` group never outlives the
lease. Today those are `release_task`, with or without `force`
(`tasks.rs:706-787`); the sweeper's expiry (`tasks.rs:868-919`);
`update_task` with a state or a re-propose (`tasks.rs:411-423`); and
`complete_task` (`tasks.rs:840-845`). For a lease that lapsed and has not
been swept yet, the sweep applies it. A
re-claim by the slot's own job does not apply it. An `abandoning` group
always becomes `abandoned`, even when the release that applies the abandon
also ends its last slot; it never becomes `finished`.

`create_group`, `abandon_group` and `add_group_jobs` are sent with the
client's own token (the lead's), as the resume loop's dispatches are
(`experiment.rs:661-680`), not with the worker's token dispatch uses for
the claim (`dispatch.rs:893`, `903`). So `created_by` is the lead's
actor, and "the creator" in the table above never means a worker.

## 2. Dispatch shape

autobahn-client's `dispatch` gains four optional arguments. Called with
`worker` and none of them, it is unchanged.

```
dispatch(task, workers: ["claude", "pi-local"], base?: "<sha>", handoff?: "latest" | "none")
dispatch(task, workers: ["pi-local"], samples: 3)
dispatch(task, group: "<group id>")                        # next planned slot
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
  and `base` differs from it, `handoff` must be given as `none`, else the
  dispatch is refused: the prompt would describe work the worktree does not
  have.
- `group` alone dispatches the group's lowest `planned` slot. `group` with
  `workers` adds slots or re-runs one (section 4).

### Order of work for a new group

1. Every check that refuses a single dispatch runs for every listed worker
   before anything is written: policy, token, environment, gateway,
   `whoami`, and that the server's tool list has `create_group`. One
   refusal refuses the group with the task unchanged.
2. The repository, the base and the handoff are resolved and the prompt is
   rendered once. A group needs a repository URL: when the task has no
   handoff, the dispatch has no `repo_url` and the project records no
   repository, a single dispatch uses the default remote with no URL check
   (`dispatch.rs:1814-1816`), but a group dispatch is refused with "set the
   project's repository or pass repo_url".
3. The client writes its group file, `<state_dir>/groups/<id>.json`: the
   group id, the task, the local repository path, the repository URL, the
   base, the handoff id, `prompt_sha256`, `task_text_sha256`, the
   dispatch's arguments (`workers`, `samples`,
   `base`, `handoff`, `repo_url`), the rendered prompt text, its template
   name and version, the prompt's authors, and this client's dispatcher
   id. It stores no remote name (below).
4. `create_group` with the prompt's sha256 and the task text's sha256. When
   the server refuses this first call (the task is leased, has another
   `open` or `abandoning` group, or is in a refused state), the client
   deletes the group file it wrote at step 3 and returns the refusal;
   nothing else was written, so the task and the state directory are as
   before the call. A JSON-RPC error response, such as an older server's
   "tool not found", counts as a refusal here, although `is_refusal`
   (`tracker.rs:79-81`) is true only for a tool error. When the call gets
   no response, the file is kept, because the server may have created the
   group.
5. Slot 0 is dispatched as a single job with that base, prompt and
   repository, and claims with `group` and `slot`.

`create_group` answers a known group id before any other check: a repeat
with the same arguments returns the group even while slot 0's job holds
the lease, and a repeat with other arguments gets a refusal of its own
("group <id> exists with other arguments"). A client never deletes the
group file after a repeated `create_group`, only after a refused first
one, because after a repeat the server may hold the group and the file is
the only copy of the rendered prompt (the server stores only its hash). A
repeat sends the `prompt_sha256` and `task_text_sha256` stored in the
group file, not freshly computed ones, so a task edited between the
interrupted call and the retry does not make the repeat differ; the
task-text check before each job (below) refuses the job instead.

A retried `dispatch` after an interruption at any step finds the task's
group file whose group the server reports `open` or does not know. A file
whose group is `finished` does not count. A group with a selection takes no
more slots, so the client removes its file once the server reports the
selection; after a selection that chose no attempt, a new
`dispatch(task, workers)` makes a new group. A `finished` group with no
selection keeps its file for `add_group_jobs`. The server allows a new
group while the finished one has no selection; `add_group_jobs` on the
finished group is then refused, so at most one group is `open`. If the
retry's arguments equal the file's, it repeats
`create_group` with the same id (idempotent) and goes on from the lowest
`planned` slot. If they differ, the dispatch is refused with the file's
path and its arguments: the lead repeats the dispatch with those
arguments, or calls `cancel_job(<group id>)`, which abandons the group or,
when the server does not know it, deletes the file. Without this check, a
later dispatch on the task would silently run the old file's workers and
prompt. An interruption inside step 5 is the single-job case and is
settled as today ("Interrupted tool calls"); its release carries
`not_started`, so the slot returns to `planned` with a start failure, and
the resume pass leaves it for the lead.

### Which repository a group pushes to

The repository is chosen once, at step 2, by today's rules for a single
dispatch (`dispatch.rs:1763-1811`): the latest non-group handoff's `repo`
when the task has a handoff, else the dispatch's `repo_url`, else the
project's repository. `repo_url` is accepted with `workers` under the same
rule as with `worker`: it is refused when it differs from the latest
handoff's repository (`dispatch.rs:1763-1774`), and used when the task has
no handoff. `handoff: none` changes only what the prompt carries, not the
repository: when the latest handoff's repository differs from the
project's, the group uses the handoff's, as a single dispatch does, and a
lead who wants the other repository cannot get it through a group.

The group file stores the repository's URL. For each job, `prepare` finds
the remote whose fetch URL is that URL (`find_remote`,
`dispatch.rs:3666-3674`), fetches from it, and sets `spec.remote_url` to
the URL, as it does today for a task with a handoff or a project
repository. Storing a remote name instead would let a remote that an
earlier job's worker re-pointed (`git remote set-url`) carry the next job's
push elsewhere.

In stage 1 every job of a group runs in the same shared repository, so
each worker after the first runs with whatever the earlier workers left in
`.git/config`. That is the case AB-191 and AB-192 already cover between
unrelated jobs on one repository, and each group job goes through the same
checks, because each is a separate `prepare` and spawn:

- at `prepare`, `find_remote` fails if no remote fetches from the URL (a
  remote re-pointed by `set-url` or `url.<base>.insteadOf`);
- at spawn, the supervisor checks that `spec.remote` still fetches from
  `spec.remote_url` (`supervisor.rs:2353-2362`), then `check_push_config`
  (`dispatch.rs:2461`, called at `supervisor.rs:2366`) refuses a
  `pushurl`, `pushInsteadOf`, `remote.pushDefault` or
  `branch.<b>.pushRemote` that client.toml's `[push]` does not list.

A refusal at `prepare` is a refusal for the resume pass and stops it for
the group; a refusal at spawn ends in `failed_start`, so the slot returns
to `planned` with a start failure and is left for the lead.

### What a group job takes from the group

`prepare` (`dispatch.rs:1737-1930`) reads `claim.latest_handoff` for the
base, the remote branch, the remote and `remote_url`, the prompt, the
prompt's sources (`dispatch.rs:1114-1119`), and `base_code`, the `code` of
every failure handoff the supervisor writes. For a group job each of these
comes from the group file: the base commit, the repository URL (and from
it the remote and `remote_url`, above), the stored prompt
text with its template name and version, the stored prompt authors, and a
`base_code` of `{repo, commit: <base>}` with no branch. The branch is
section 3's.

Every job gets the stored prompt text, so a client upgrade during a group
does not change the prompt. Before each job the client compares the task
text's sha256 with the group's. If the title, body or acceptance criteria
changed, the job is refused with that reason, and the lead abandons the
group or restores the text.

### The result

```json
{
  "group": "<group id>",
  "task": "AB-518",
  "base": {"repo": "<url>", "commit": "<sha>"},
  "jobs": [
    {"id": "<job id>", "slot": 0, "worker": "claude", "branch": "task/ab-518-<group id>-<job id>", "phase": "running"}
  ],
  "planned": [{"slot": 1, "worker": "pi-local"}]
}
```

### The next job

The client's background loop that resumes parked experiment tasks
(`experiment.rs`, `resume`) gains a second pass, for every project and not
only those in `[resume.projects]`. For each group file whose `profile` and
`client_config` match this client's (the session and socket parts of the
dispatcher id are not compared, so a lead that ends its session leaves the
group to the next client on the same profile), it dispatches the lowest
`planned` slot with no `start_failures` when all of these hold: the group
is `open`; the task is not done or canceled; the task's `lease_actor_id` is
null; no slot is `claimed`; and the previous job of the group is `done`
with no `release.pending.json` or `attempt.pending.json` left. A slot whose
start failed is left for the lead, who dispatches it with `dispatch(task,
group)` once the cause is fixed, so a failure that repeats (an unreachable
base, a missing worker program, a branch name over the limit) is not
retried every interval. A slot still `claimed` while the task's
`lease_actor_id` is null, and whose job is `done` or has no control
directory in this state directory, stops the pass, and `job_status` on the
group names it with its `start_failures`; the lead replaces it. The control
directory is created before the claim (`dispatch.rs:1015`), so a slot
claimed with no control directory is one whose dispatch abandoned the job
after the claim: a claim whose response was lost (`dispatch.rs:1042-1045`),
or a `release_prior` or supervisor-did-not-start release whose result was
discarded (`dispatch.rs:1063-1068`, `1390-1395`). A release that got no
response and was not kept leaves the same state with the job `done`.

Every update of a group file (the resume pass's stop and errors, a pending
`request`, removal) is a read-modify-write made under a lock file of its
own, `<state_dir>/groups/<id>.lock`, written to a temporary file and
renamed, so two clients on one state directory do not overwrite each
other's fields. It is not the task lock (`take_task_lock`,
`dispatch.rs:1246`), because a running job's supervisor holds that until
the job ends, and a cancel or an added slot must not wait for it. The
`.lock` file is not deleted with the group file (the client's `gc` removes
it once the task is done; implementation task 3), so every client locks the
same file; an update that finds no group file under the lock writes
nothing, so a removed group file is never recreated. The group lock is
never held while taking the task lock or while waiting on the server.

For `add_group_jobs`, the client writes a new `request` id with the call's
arguments into the group file before the call, reuses it when a retried
`dispatch(task, group, workers)` has equal arguments, and removes it when
a response arrives. A later deliberate call with the same arguments
therefore gets a new id and adds slots. A `dispatch(task, group, workers)`
whose arguments differ from a pending `request` is refused, naming the
pending request and its arguments, because that request may have added
slots on the server; the lead repeats the pending call first.

The pass records every error its dispatch returns in the group file, with
the job id when there is one, and `job_status` on the group shows the
newest. A refusal (the task text's hash changed; a worker's environment,
token or gateway token file is missing, `dispatch.rs:888-910`; "already
has a job on this machine", `dispatch.rs:940-956`; no remote fetches
from the group's repository URL) also stops the pass for
that group until the lead's next `dispatch(task, group)`. The stop is a
field in the group file, so every client on the state directory sees it,
and the lead's `dispatch(task, group)` clears it. An "already has a job"
refusal that names a job of the same group is not a stop: it means another
client's pass on the same state directory dispatched the slot first, and
the pass skips the group for this interval. An error with no
response from the server, such as a failed `whoami` during an outage, is
retried at the next interval, as is any other local error, such as "job
<id> is being recovered" (`dispatch.rs:948`) or a task-lock timeout. A
group whose task is done or canceled, or
whose group is abandoned, has its file removed.
Without a running client, the lead calls `dispatch(task, group)`; any
client of the same state directory can, because the group file is there.
With `[resume] interval_minutes = 0` (`config.rs:341-348`) the loop does not
run, so neither pass runs and the lead dispatches each slot.

When every slot is `ended`, `canceled` or `replaced`, the server sets the
group `finished`.

`max_jobs`: each job counts against its worker's cap and queues as today
(subsection 4 of "Job supervisors"). Stage 1 runs one job of a group at a
time, so a queued job delays only its group.

`wait_job` and `job_status` accept a group id and return the group: its
base, its state, every job's view and the planned slots. `wait_job` on a
group id returns when the group is not `open`; when the group needs the
lead (the resume pass is stopped for it, its lowest `planned` slot has
`start_failures`, a `claimed` slot has stalled as above, or
`interval_minutes` is 0 with no job of the group running and a `planned`
slot left); when any job of the group ends after the call;
or at its timeout, whichever is first. The view says which.

### Canceling a group

`cancel_job` accepts a group id. For a group it:

1. calls `abandon_group(group, "canceled by <caller>")`. With a job
   running, the group becomes `abandoning` and the server refuses the next
   slot's claim from then on, so no client's resume pass or `dispatch(task,
   group)` can start another job, whichever machine or session it runs in;
2. cancels the group's running job, if its control directory is in this
   state directory, as `cancel_job` does for a job id, and waits up to 60 s;
3. returns the group's view. When the job has released, the server has
   already applied the abandon in the release's transaction, and the group
   is `abandoned`.

On a `finished` group with no selection, `cancel_job(<group id>)` calls
`abandon_group` and has no job to cancel. With the task's `lease_actor_id`
null the group becomes `abandoned` and every client removes its group
file. With it set the refusal is returned and the file is kept; the lead
repeats the cancel after the lease ends. A lead uses this to close a
group it will not select from: the group then takes no `add_group_jobs`,
and `select_attempt` is still allowed on it (section 5). On a group with a
selection, `cancel_job` is refused; there is nothing left to cancel.

A running job on another machine's state directory is not canceled; the
returned view names it, and the group stays `abandoning` until that job
releases or its lease is swept. When a sweep applies the abandon, the
`group_abandoned` event follows `lease_expired`, so the job's lease check
(`lease.rs`, `allowed`) reports the lease lost and the job does not
re-claim; it ends as a job whose lease was lost does today. A canceled
job's release carries
`job_outcome: canceled` if its worker had not started, else the worker's
handoff ends the slot as today. Every client removes its group file once
the server reports the group `abandoned`. A group id the server does not
know (a group file whose `create_group` never got a response and was never
repeated) has its file deleted.

Group state transitions for a cancel, and for a `finished` group:

| From | Event | To |
|---|---|---|
| `open`, `lease_actor_id` null | `abandon_group` | `abandoned`; `planned` slots dropped; `group_abandoned` |
| `open`, `lease_actor_id` set | `abandon_group` | `abandoning`; no task event |
| `abandoning` | any transaction that clears the task's lease (section 1), or a repeated `abandon_group` once `lease_actor_id` is null | `abandoned`, even if the last slot ended in the same transaction; `planned` slots dropped; `group_abandoned` in the same transaction |
| `abandoning` | first claim of a `planned` slot, `add_group_jobs` | refused |
| `abandoning` | re-claim by the `claimed` slot's own job | accepted |
| `finished`, no selection, `lease_actor_id` null | `abandon_group` | `abandoned`; `group_abandoned` (no slot is `planned`, so none is dropped) |
| `finished`, no selection, `lease_actor_id` set | `abandon_group` | refused; the lease may be a `pickup` or a single dispatch (allowed once the group is `finished`), or a group job whose slot ended by its attempt upload while its release has not reached the server, and the event would end that holder's lease check |
| `finished`, no selection, `lease_actor_id` null, no other `open` or `abandoning` group | `add_group_jobs` | `open` (section 4) |
| `finished` or `abandoned`, with a selection | `abandon_group`, `add_group_jobs` | refused |
| `abandoned` | `add_group_jobs` | refused |

The race this closes: with only a job-id cancel and an `abandon_group`
refused while the task is leased, a lead's `cancel_job(job)` followed by
`abandon_group` leaves a gap after the job releases, in which a resume pass
dispatches the next `planned` slot.

## 3. Branches

Every group job's local and remote branch is `task/<ref>-<group id>-<job
id>`, created at the group's base with `git worktree add -b <branch>
<base>`. A group job never pushes to `task/<ref>` or to the handoff's
branch. Job ids are unique, so two jobs of one task never collide, and
every push makes a new branch, so `choose_push`'s `Replace` and `Side`
plans (`dispatch.rs:2598-2617`) do not arise.

The group id in the name, which starts with `g`, separates a group job's
branch from a single job's side branch, `<remote_branch>-<job id>`, which a
single job pushes when the remote branch moved. With group and job ids of
about 30 bytes each, the name stays under `MAX_JOB_BRANCH_LEN`, 120 bytes
(`shared_state.rs:569`), for a ref of up to about 50 bytes; a longer ref
fails the dispatch as today. `side_branch_name` (`supervisor.rs:3608-3617`)
calls `strip_job_suffix` (`supervisor.rs:3621-3629`) in a loop, then
appends the job's id. On `task/<ref>-<group id>-<job id>` the first call
strips the trailing job id. The second call stops at the group id: its
last four `-`-separated parts have the job id's form, but `is_job_id`
(`shared_state.rs:750-768`) requires the first part to be hex, and the
group id's first part starts with `g`. So the loop leaves
`task/<ref>-<group id>`, and appending the job id gives back the group
job's own branch: every side push (the stop path, finish and recovery)
goes to that branch. That is the right target for a group job, which owns
its branch; implementation task 3 tests it. The job-branch record's merge is
`refs/heads/<branch>`, which the record rule's first clause
(`shared_state.rs:782`, `branch == m`) already matches. `complete`'s local
deletes already cover `task/<ref>-*`.

### Attempts are not independent

A worker can read what another job of its group produced, by three routes.
None of them is closed in either stage.

Git. A later job of a group runs after the earlier jobs have pushed, in the
same shared repository. After its push, a group job's supervisor, in its
end-of-job cleanup after the release and the attempt upload, detaches its
worktree's HEAD if the worktree is kept, and deletes the local branch and
its remote-tracking ref; git refuses to delete a branch checked out in a
worktree. That removes the branch from `git branch -a` until the next
fetch, and no further. A later worker's `git fetch` with the default
refspec (`+refs/heads/*:refs/remotes/<r>/*`) brings every earlier slot's
branch back; `git ls-remote` lists them; and a kept worktree's HEAD keeps
its commits visible to `git log --all` until the worktree is removed.

The filesystem. Every job's directory is a sibling under
`<state_dir>/jobs/<id>` (`jobfiles.rs:616-617`), and the worker is given its
own as `AUTOBAHN_JOB_DIR` (`dispatch.rs:1182`), so its parent lists every
other job. The worktree and `trajectory/` are inside the job directory
(`dispatch.rs:974`, `1880`). The worker runs as the user with no sandbox
(`shared_state.rs:9-10`), and an ended job's worktree and `trajectory/`
stay on disk until the gc retention removes them (`gc.rs:20-38`, rules 4
and 5). So a later worker can read an earlier worker's whole transcript,
not only its code. In stage 2 it can also read a running sibling's
transcript as it is written.

The server. A worker's token reads the task's history, handoffs and
attempts (`get_task`, `list_handoffs`, `list_attempts`; these check only
the caller's customer visibility, `tasks.rs:141-154`), and would read
`get_group`, so a later worker can read an earlier job's handoff and its
branch name. A Claude Code worker also has the MCP servers of the profile
it runs in, and calls them as the profile's actor, which can be the lead's
own (`docs/design.md:1231-1236`), so the server cannot tell those reads
from the lead's. The same route allows writes: a worker running in the
lead's profile can call the `autobahn` server's `abandon_group` as the
group's creator, or `review_attempt` on an earlier slot's attempt. The
worker's own autobahn-client refuses `cancel_job` (section 2,
implementation task 3), which covers only that client. `select_attempt`
is refused while a job holds the lease (section 5).

So in stage 1 the order of the jobs can change their results: the second
worker can see, and copy or avoid, the first worker's solution. Stage 2
starts the jobs together, which removes the git and server routes until the
first sibling ends and pushes, and opens the live filesystem route. The
existing twin pairs have the same exposure: their jobs are siblings in one
state directory and push to one repository.

What was considered to narrow it, and why it is not in stage 1:

- Per-group job directories with mode 0700. Every worker runs as the same
  user as every other job and as the client, so file permissions do not
  separate them. Separating them needs a user or a container per job,
  which autobahn does not have. That is a sandbox, outside this design.
- Removing an ended slot's worktree and `trajectory/` before the resume
  pass starts the next slot. It narrows the filesystem route in stage 1
  only, leaves the git and server routes, and does nothing in stage 2.
  Other copies stay: the job's `worker.log`, which gc keeps (`KEEP`,
  `gc.rs:70-77`), and, for a Claude Code worker, the session Claude Code
  saves under its profile's `projects/` directory, named from the working
  directory, which contains the job id; the documented worker command
  (`config.rs:23`) does not pass `--no-session-persistence`. I have not
  checked that Claude Code saves the session in `-p` mode. The worktree can
  be removed only after gc rule 5's check for uncommitted or unpushed work
  (`gc.rs:22-31`). For a project not opted in to training the server
  stores no trajectory (`training.rs:414-467`), so the removed trajectory
  would be gone before anyone had read it. Owner question 3 offers it as
  an option.
- Pushing group jobs to a ref outside `refs/heads/` (for example
  `refs/autobahn/groups/<group id>/<job id>`), which the default fetch
  refspec does not cover. It stops only a fetch with the default refspec:
  `git ls-remote` lists every ref, and `git fetch <remote> <ref>` fetches
  one by name. Every reader of an attempt's `code.branch` assumes a branch
  under `refs/heads/`: `prepare`'s fetch refspec (`dispatch.rs:1778-1781`),
  `pickup`'s fetch, the job-branch record and `complete`'s deletes, so the
  chosen attempt would have to be pushed again as a branch for its pull
  request. I don't know whether every remote the client pushes to accepts
  pushes outside `refs/heads/` and `refs/tags/`.
- Refusing a worker actor's reads of an open group's handoffs and
  attempts on the server. It does not close the server route: a Claude
  Code worker reads through the profile's actor as well as its worker
  token (above). It would close it only together with a rule that keeps a
  worker from the profile's MCP servers.

Detection instead. When the supervisor builds a group job's attempt, in
the shared builder that finish and recovery both call (the
`attach_trajectory` call at `supervisor.rs:1448`), it searches the job's
trajectory files for the job id of every other job of the group. It reads
those ids from the `group` field of every job's `state.json` in the state
directory, which needs no server and covers every job of the group, since
groups do not span state directories (non-goals). A sibling's job id is
part of its branch name and its job directory's path, so a fetch's output,
a listing of `<state_dir>/jobs`, a read of its files and a `get_task` or
`list_handoffs` result each contain it. The group id is not searched: it
is in the job's own branch name.

The attempt records one entry `{job, sources}` in `sibling_refs` for each
sibling id found, where `sources` lists each source in which the id
appears at least once. A worker that reads a sibling's id through
`get_task` and later fetches the sibling's branch gets `server` and
`other`, and also `input` when the fetch names the branch. The sources
are:

- `input`: the id is in the input of a tool call that is not to a listed
  MCP server (below), whatever came before it. `git show
  origin/task/<ref>-<group>-<job>:src/x.rs` or a `cat` of a path under a
  sibling's job directory names the id in its input even when its output
  does not;
- `server`: the id is in the result of a tool call named
  `mcp__<server>__<tool>`, where `<server>` is in `autobahn_mcp_servers`
  (default `["autobahn", "autobahn-client"]`, the names docs/agents.md
  registers and the `mcp__autobahn__<tool>` naming it states at line
  217). The client's own `job_status`, which lists recently finished
  jobs, counts as `server`;
- `other`: the id is in the result of any other tool call: every tool
  whose name does not match the rule above, in any format, including a
  shell command (`git fetch`, `ls`, a `curl` to the server's HTTP API), a
  file read, and an `Agent` or `Task` subagent's result;
- `unclassified`: the id is in the model's own text and no tool result
  earlier in the trajectory contains it, or it is in a trajectory format
  the client has no parser for. A restatement of an id the worker already
  read in a tool result is not `unclassified`.

A bare `git fetch` or `git pull` prints every new remote branch, earlier
slots' branches included, so a worker that runs one gets `other` without
reading the sibling's work. The reopen condition counts it, so it can fire
on routine fetches. `other` alone cannot tell fetch output from a
deliberate `ls` or a decorated `git log`; a deliberate `git show` of a
sibling's branch or a `cat` under its job directory also records
`input`.

For pi-session-jsonl the client reads the tool name of each `toolResult`.
I have not checked how pi names an MCP tool in its session file: the
repository's only pi fixture
(`crates/autobahn-types/tests/fixtures/pi-large-tool-result.jsonl`) has no
MCP call, and the documented pi command passes `--no-mcp`
(`config.rs:13`). Implementation task 3 captures a pi session with an MCP
call, from a command without `--no-mcp`, and writes pi's rule from it;
the search does not ship for pi-session-jsonl without that rule.

`autobahn_mcp_servers` is a client.toml key at top level, with an optional
per-worker override, because a worker's `command` can start it in
another profile (for example through `env CLAUDE_CONFIG_DIR=<dir>`),
whose MCP servers may have other names. A worker's `env` cannot do this:
it lists names of variables copied from the client's own environment
(`dispatch.rs:721-727`). Like every added
key, a client.toml with it is refused by older clients, since `Config` is
`deny_unknown_fields` (`config.rs:81`). When a profile registers the
servers under other names that are not listed, their calls count as
`other`, so the error over-reports `other`.

`server` matches are expected: `get_task` returns the task's history by default
(`mcp.rs:634`), and every `task_claimed` event carries the claiming job's
id as `agent.session_id` (`tasks.rs:653`), so a worker that orients with
`get_task` sees every earlier slot's job id. `sibling_refs` is `[]` when
the search ran and found nothing, and `null` when it did not run (no
trajectory, or an attempt outside a group). `get_group` and `groups.jsonl`
carry it. The search runs in the client because the server keeps no
trajectory for a project that is not opted in. A match means the
sibling's id reached the worker's transcript, not that the worker used the
sibling's work; a read whose input and output both lack a job id (`git
log --all` without decoration, `git show <sha>`) is not found. In stage 1
only earlier slots exist when a job ends, so an attempt in slot 0 cannot match.

Reopen condition: among the attempts in slot 1 or later of the first 20
groups, if more than one in ten has `input`, `other` or `unclassified` in
any entry's `sources`, owner question 3 is asked again with the counts of
attempts with each source and the lead's records of them. The lead reads
each matching trajectory when it reviews the attempt and records what it
found on the group. gc removes an uploaded job's `trajectory/` after
`uploaded_retention_days` (gc rules 4 and 7, `gc.rs:15-21`, `40-49`),
which is 1 day by default (`config.rs:398`). Every group job uploads an
attempt, and rule 7 counts a job as uploaded whether or not the server
stored the content, so for a project not opted in to training (where the
server keeps no trajectory) a matching trajectory is gone about a day after
its job ends. The lead therefore reads it when it reviews the attempt,
within that day, or `uploaded_retention_days` is raised for the trial's
projects.

What stage 1 gives a consumer besides `sibling_refs`: each attempt in
`get_group` and in `groups.jsonl` carries its `slot` and `started_at` (the
slot's `claimed_at`, the time its job claimed it), so a consumer can
detect order effects and compare first-slot attempts only. A lead can
alternate the order of `workers` from one group to the next, so that each
worker runs first in half of the groups.

In stage 1 the jobs of a group do not overlap, so AB-193's warnings do not
arise between them. In stage 2 they do, and AB-193 lands first.

What `complete` with state `done` deletes, in addition to what it deletes
today:

- For every attempt of the task's groups that is not the chosen attempt of
  the newest selection across the task's groups: the remote branch with
  `git push --force-with-lease=<branch>:<attempt's commit> --delete`, and
  the job worktree when clean. A branch whose tip moved since the attempt
  was recorded is kept and named in a warning.
- The chosen attempt's remote branch, when its work is in the default
  branch by the three tests `complete` uses for `task/<ref>`.

`select_attempt` deletes nothing, so a later selection can still name any
attempt and `pickup` can fetch its branch. A task whose selection chose no
attempt goes back to `ready` with its group branches in place; a later
group adds more, and `complete` deletes all of them. A project that is not
opted in to training stores no diff, so after `complete` a not-chosen
attempt's code is gone from the remote's branches.

## 4. Task state

Each job moves the task as a single job does today: `claim_task` to
`in_progress`, then to `review` when it succeeded, else to `lost_state` of
the state it was dispatched from (`supervisor.rs:1024-1029`: `review` and
`blocked` stay, anything else goes to `ready`). A `blocked` task can be
dispatched and stays `blocked`, as today.

So the task is in `review` after the first successful job, while later
slots are still planned. The group's state says whether it is complete:

| Group state | Meaning | Changes on |
|---|---|---|
| `open` | slots planned or running | `create_group`; `add_group_jobs` on a `finished` group |
| `finished` | every slot `ended`, `canceled` or `replaced` | the server, when the last slot ends |
| `abandoning` | a job is running; no slot will be started | `abandon_group` while the task's `lease_actor_id` is set (section 2, "Canceling a group") |
| `abandoned` | no more jobs | `abandon_group` with `lease_actor_id` null, on an `open` group or a `finished` one with no selection; an `abandoning` group's lease ending; the task moving to `canceled` |

While a group is `open`, between jobs the task has no lease, and these are
refused by the server:

- `claim_task` without the group's `group` and `slot`, so neither a single
  `dispatch` nor a `pickup` claims the task between the group's jobs;
- a move to `done` by any call (`complete_task`, `update_task`,
  `release_task` with `force`).

The same calls are refused while a group is `abandoning`; it becomes
`abandoned` in the transaction that ends the job's lease, so no call can
land between the two.

A move to `canceled` by any call abandons the group in the same
transaction. `get_task` shows the group and its state. These refusals
apply only to a task with an `open` or `abandoning` group, which no task
has today, so a
single `dispatch` of any other task is unchanged. A lead who needs the task
back abandons the group first.

### Re-running a job

A job that failed for a reason outside the worker (a gateway outage, a full
disk, a lost lease) is re-run with `dispatch(task, group, workers: [w],
replaces: <job id>)`, which calls `add_group_jobs` and then dispatches the
new slot:

- Allowed while the group has no selection, and the replaced job's slot is
  `ended` with a `failed` attempt or no attempt uploaded yet, `canceled`,
  or `claimed` while `lease_actor_id` is null (the table in section 1).
- The replaced slot becomes `replaced`, and the new slot records
  `replaces_job_id`. The new job starts from the group's base with the
  group's stored prompt.
- The replaced job's attempt is kept, including one uploaded later from
  `attempt.pending.json`; the export finds it replaced through its job id's
  slot. It is still listed and can still be reviewed, and the export
  leaves it out of pairs (section 7).
- `group` with `workers` and no `replaces` adds slots for more samples and
  reopens a `finished` group.

Whether a failure was outside the worker is the lead's judgement. The
server records only that the lead replaced the job.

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

- The group is `finished`, or `abandoned` with at least one attempt.
- The task's `lease_actor_id` is null (section 1).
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
- The caller has `can_accept` and is not an actor of any job in the group.
  `can_accept` is false for an actor created with `token-create --worker`
  (`crates/autobahn-server/src/main.rs:126-131`, `382`) and for any actor
  that has recorded an attempt (`training.rs:484-491`), so a worker token
  that recorded any attempt is refused by the first test. The second test
  covers a worker token whose actor has not recorded one yet, and any
  other actor that ran a job of the group.

Effects, in one database transaction:

- A row in `group_selections`. A later `select_attempt` on the same group
  records a new row and the newest one counts, as for reviews, until the
  task is `done` or `canceled`.
- With a chosen attempt, a task handoff inserted directly (not through
  `write_handoff`, whose lease rules do not fit a task nobody holds),
  authored by the selecting actor: its code is the chosen attempt's
  `{repo, branch, commit}`, and its body is a first line naming the group,
  the chosen attempt and the reason, followed by the chosen attempt's
  handoff body, cut to fit `MAX_HANDOFF_BYTES` (64 KiB, `handoffs.rs:65`)
  with a line saying so. It is not a group handoff, so it is the task's
  current handoff, and `pickup` and a later `dispatch` start from the
  chosen commit with no change to either.
- With `chosen` null, the task goes to `ready`.
- An `attempt_selected` event with the group, chosen, ranking and reason.

### Reviewing the attempts

The lead reviews each attempt without claiming the task: it fetches the
attempt's branch from `get_group` or `list_attempts` and checks it out in a
worktree of its own, then records `review_attempt` as today. `pickup` is
refused while the group is `open`, and after it finishes `pickup` checks
out the latest non-group handoff, not an attempt, so the delegate skill's
review step that starts with `pickup` changes for a group (implementation
task 8). A lead that claims the task anyway must release it before
`select_attempt`, which is refused on a leased task.

The lead then merges the chosen branch through a pull request from
`task/<ref>-<group id>-<job id>`, and completes the task as today.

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
  "group": "<id>", "project": "AB", "task": "AB-518", "state": "finished",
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
      "slot": 1, "started_at": "<rfc3339>", "sibling_refs": [],
      "agent": "pi", "model": "<model>", "served_models": [], "model_mismatch": false,
      "outcome": "succeeded", "error": null, "replaced_by": null,
      "commit": "<sha>", "branch": "task/ab-518-<group id>-<job id>",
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
- `sibling_refs` is section 3's list of entries (`{job, sources}`) for other
  jobs' ids in the attempt's trajectory, `null` when the search did not
  run.
- `tier` is the attempt's index in the ranking, null for a rejected or
  failed attempt.
- `--exclude-model` and the prompt check apply per attempt: an excluded
  attempt is listed with its metadata, without `messages` or `diff`, and
  with `excluded` true.
- A group is written when it has a selection, whatever its state. An
  `abandoned` group can have one (section 5 allows `select_attempt` on an
  abandoned group with at least one attempt), and its record carries
  `"state": "abandoned"`, so a consumer can drop it; its attempts are as
  comparable as a finished group's, since they share the base and prompt.
- The manifest counts groups written and groups skipped by reason (`no
  selection`).

`dpo_attempts.jsonl`: attempts with a `group_id` leave the existing pass,
which pairs by task, base and `prompt_sha256` and would otherwise pair
replaced and failed attempts (`is_bad` counts any rejected attempt,
`dataset.rs:267-269`). A second pass makes their pairs from the newest
selection: the higher of two attempts in different tiers, or an accepted
attempt against a rejected one that succeeded and is not replaced, is
`chosen`. The chosen side must also pass `is_good` (`dataset.rs:258-264`),
as in the existing pass: succeeded, accepted by its newest review, its
handoff's claims checked, none unsupported. The verdict alone is not
enough, because a selection says which attempt was better, not that its
handoff's claims hold. The rejected side needs only its place in the
ranking, or a `reject` verdict. A selection whose higher attempt was
reviewed without claims therefore gives no DPO pair; `groups.jsonl` still
has it. Ties, replaced attempts and failed attempts form no pair. The
existing requirement that both conversations start with the same system
prompt, user message and tools still applies, so a Claude Code attempt and
a pi attempt never form a pair there. `groups.jsonl` carries those
comparisons for a consumer that builds its own pairs.

Two pi attempts share a system prompt only if the paths in it match. pi's
system message includes the working directory, and the client replaces the
job's worktree path with `/workspace` before upload
(`WORKDIR_PLACEHOLDER`, `dispatch.rs:113`, applied at
`dispatch.rs:3090-3091`), so attempts from different job directories
compare equal. Implementation task 6 tests this.

For reading without the admin export, the server's MCP gains
`list_groups(project?, task?, state?)` and `get_group(group)`, returning the
group, its slots (with `slot` and `claimed_at`) and jobs, their attempts'
ids, outcomes, code (repository, branch and commit), `slot`, `started_at`,
`sibling_refs` and newest verdicts, and the newest selection, with no prompt, trajectory or diff. `catch_up` gains the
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
`create_group` before any claim; the server's refusal is a response, so
the client deletes the group file it wrote at step 3, and the task and the
state directory are unchanged.

Upgrade notes:

- Upgrade the server before any client.
- Restart every client that shares a state directory together, lead
  sessions included, and let supervisors started by the older binary
  finish their jobs. Group jobs are written with schema 3 (section 1); an
  older client or supervisor does not cancel, extend or recover them.
  Single jobs keep schema 2 and are unaffected.

## Stage 2: concurrent jobs

Whether and when to build this is owner questions 1 and 2. Stage 2 starts the jobs
together, so no job starts with a sibling's finished work already pushed;
section 3's routes stay open between running siblings and after the first
one pushes. The wall-time input is the
twin pairs' task events ("Success criterion and non-goals"), and the
decision can be revisited with stage 1's measured group wall times. Stage
1's server schema, selection and export are reused; what changes is
leasing, locking and recovery. Concurrent jobs touch every lease-gated call
and the recovery design; the rules below are what it needs.

### Leases

The task gets `lease_group_id`. Each `group_jobs` row gains `actor_id`,
`lease_expires_at` (60 minutes, as `LEASE_MINUTES` in `dispatch.rs:80`),
`handoff_id` and `attempt_id`. Stage 1's `claimed` state splits into
`running` and `lost`, and `ended` records its outcome (`succeeded`,
`failed`, `canceled`).

`claim_group(task, group, jobs: [{job, slot, actor}])`, called by the
dispatching client with the lead's token, claims every planned slot at once
and takes the task's lease for the group. The task's `lease_actor_id` is
that caller, which must not be any of the group's worker actors.

- Every lease-gated call is refused on a task with `lease_group_id` set,
  for every actor including the holder: `claim_task`, `write_handoff`,
  `release_task` without `force`, `complete_task`, `log_progress` without
  `job`, and `update_task` with a state. `release_task` with `force` by a
  trusted actor that is not an actor of a job in the group ends every
  running job as `lost` ("Interrupted dispatch").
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

### The lease check

S1's classification from the task's history is rewritten
over job events: own when the job's `job_claimed` event exists, no later
`job_claimed` for the job by another session, no `job_ended` or
`job_lease_expired` for it, and its row's actor is `worker_actor`;
released when its `job_ended` exists (recorded by this job's key); only
swept when the only later event is `job_lease_expired`. Every S13 row that
involves a release gets a group counterpart in the tests.

### Locks

Group jobs hold no task lock after `dispatch` returns. `dispatch`
holds `task-<hex>.lock` from the unfinished-job scan until every job's
control directory exists (each in phase `dispatching`, with the group id)
and `claim_group` has returned. After that the server's group lease refuses
a second dispatch, and the scan finds the group's unfinished jobs. A
recovery process of a group job does not take the task lock. Sharing one
lock description across the group's supervisors was considered and
rejected: a recovery process started by a finder takes the lock through a
new description (`supervisor.rs:618-622`) and would wait on the live
siblings, then mark its own lease lost (`supervisor.rs:4738-4760`).

### Interrupted dispatch

Control directories are written before
`claim_group`. A retried `dispatch` finds jobs in `dispatching`. If
`claim_group` was recorded and no job of the group started, the retried
`dispatch` itself calls `release_task` with `force`, with the lead's
token, the one that called `claim_group`, then goes on as today. A
supervisor's recovery process does not make this call. It holds only its
worker's token, and that token could make it: a worker actor is created
with `token-create --worker`, which sets `can_accept` false and leaves the
actor trusted unless `--held` is also given
(`crates/autobahn-server/src/main.rs:120-137`, `378-384`), and
`release_task` refuses `force` only to a held actor (`tasks.rs:748-752`).
It must not, because a recovery process reads only its own job's state: it
cannot tell that a sibling started, and a forced release ends every running
job of the group as `lost` (above). So the server refuses `release_task`
with `force` on a task with `lease_group_id` set from an actor of any job
in the group, and the client does not send it from recovery. Recovery of
such a job marks it not started and leaves the group lease to the retried
`dispatch`, to the lead, or to the sweeper once no job lease is live.

### Task state

The task moves when the last job ends: to `review` if any
succeeded, else to `lost_state` of its prior state.

## Implementation tasks

To file in the dispatch workstream, in this order. Each gets its tests in
its acceptance criteria when filed.

1. Server: groups. Migration with `attempt_groups`, `group_jobs`,
   `group_selections`, `attempts.group_id`, `attempts.sibling_refs` and
   `handoffs.group_id`;
   `create_group` and `add_group_jobs` (with `request` for idempotency),
   each refused while `tasks.lease_actor_id` is set, and at most one `open`
   or `abandoning` group per task; `abandon_group` with the `abandoning`
   state, applied in the transactions that clear the task's lease (release,
   forced release, sweep, `update_task` with a state, `complete_task`),
   with a test that a first claim of the next slot is refused between a
   job's cancel and its release; `group` and `slot` on `claim_task`, with
   `claimed_at`, and a first claim refused while `lease_actor_id` is set,
   while another slot of the group is `claimed`, or while the group is not
   `open`; `job` and `job_outcome` on `release_task` and the slot
   transitions; group handoffs and the group of an attempt derived from the
   job id; the newest-handoff queries skipping group handoffs; the refusals
   and the cancel rule of section 4; `abandon_group` on a `finished` group
   with no selection (section 2's table); `get_task` showing the group. The
   design text moves into `docs/design.md`.
2. Server: `select_attempt` with the selection handoff, `attempt_selected`,
   `list_groups`, `get_group`, the `catch_up` kinds.
3. Client: group dispatch. `workers`, `samples`, `base`, `handoff`,
   `repo_url` and `group`; the group file with the repository URL and the
   dispatch's arguments, deleted when `create_group` is refused and kept
   when it gets no response, and a retry with other arguments refused;
   group-file updates under `groups/<id>.lock`, and `gc` removing the
   lock file once the task is done;
   every `prepare` input of section 2 taken from it, the remote found by
   URL for each job; `cancel_job` on a group id (section 2, "Canceling a
   group"), with a test that no next slot is dispatched by a resume pass
   that runs between the cancel and the release; branch `task/<ref>-<group
   id>-<job id>` from a commit, with the worktree detached and the local
   branch and tracking ref deleted in end-of-job cleanup; `job` and
   `job_outcome` on every release made before a worker ran, with dispatch's
   start-timeout cancel marked apart from `cancel_job`'s; the resume pass's
   recorded errors, its stop on refusals and retry on other errors, and its
   stall report for a `claimed` slot whose job is `done` or has no control
   directory; `group` and `group_slot` in `state.json` (schema 3 for group
   jobs only, `upgrade_schema` limited to schema 1, and a test that a
   schema-2 single job recovered by the newer binary keeps `stage1_owned`
   false, and a test of an older client settling a group job in
   `dispatching`) and on `Secure::claim`'s re-claim, with S2 and S4
   re-claim rows in the tests; the next slot in the resume loop; `wait_job`
   and `job_status` on a group id; `cancel_job` on a `finished` group; the
   supervisor's `sibling_refs` search in the shared attempt builder, with
   sibling ids from the state directory's `state.json` files; the
   `autobahn_mcp_servers` key (top level and per worker), with a test
   that a name outside the default is classified `server` once listed; a
   captured pi session with an MCP call as the fixture for pi's rule; and
   tests
   that a trajectory containing an earlier slot's job id records it with
   its sources, an id read through `get_task` and then restated by the
   model records only `server`, `get_task` followed by a `git show` of a
   sibling's branch records `server` and `input`, one containing only its
   own branch name records `[]`, the
   search runs for an attempt built by recovery, and an attempt built
   while the server is unreachable still gets the full list; a test
   that `cancel_job` with a group id is refused in a worker's client by
   the existing `refuse_in_worker` check
   (`crates/autobahn-client/src/mcp.rs:292-301`, called at `470`). Tests for
   each release path (finish, the
   fallback `write_handoff`, the stop path, recovery, a resumed
   `release.pending.json`, an interrupted dispatch) showing the handoff
   stored as a group handoff, including two samples of one worker actor.
   Depends on 1.
4. Client: re-run and added slots (`replaces`). Depends on 3.
5. Client: `select_attempt`, and `complete`'s deletes for group branches.
   Depends on 2 and 3.
6. Export: `groups.jsonl`, group attempts out of the existing
   `dpo_attempts.jsonl` pass and into the selection pass with `is_good` on
   the chosen side, `slot`, `started_at`, `sibling_refs` and the group's
   `state` on each
   record, abandoned groups with a selection written, manifest counts,
   and a test that two pi attempts from different job directories convert
   to the same system prompt. Depends on 2.
7. Web UI: the group on the task page. Depends on 2.
8. Skills: the `delegate` skill's procedure for a group (dispatch, review
   each attempt from its branch without `pickup`, select) and the lead
   skills' handoff fields for groups.
   Depends on 5.

Stage 2 is not filed until the trigger in owner decision 2 is met.

## Owner decisions

The owner answered the four questions below on 2026-12-14, each with the
recommended option:

1. Build stage 1 first.
2. Build stage 2 when the median saving per group exceeds a limit the owner
   sets, checked over the twin pairs and again over the first 20 stage 1
   groups. The limit is not set yet; the lead asks for it when it reports
   the first median, with the number of pairs behind it.
3. Accept stage 1 with controls: `slot` and `started_at` on every attempt,
   the lead alternating worker order between groups, and `sibling_refs`
   with section 3's reopen condition. Option 2 is not added to task 3.
4. Default to `[[chosen], [every other accepted attempt]]`, and require a
   full ranking when three or more attempts are accepted.

## Owner questions

The questions as they were put to the owner. Each lists its options,
recommended first, with what each costs. Question 2 was asked only because
question 1's answer was stage 1.

### 1. Which stage to build first

AB-518 asks for attempts started together. Stage 1 meets the one base and
the one prompt but not the simultaneous start.

1. Build stage 1 (recommended). Cost: a group's wall time is the sum of
   its jobs' spans plus up to one resume interval per job after the first
   ("Success criterion and non-goals"), and the order effects of section
   3. It changes no lease, lock or recovery path, and the twin workaround
   stops once it ships.
2. Build stage 2 directly. Cost: all of stage 1's server schema, selection
   and export, plus a second lease kind (`lease_group_id` and per-job
   leases, with `claim_group`, `end_job`, `reclaim_job` and `log_progress`
   with `job`); a refusal added to every lease-gated call; the sweeper's
   job pass; the S1 lease check rewritten over job events, with a group
   counterpart for every S13 row that involves a release; the lock change;
   and AB-193 landed first. The trial keeps twin tasks until all of it
   ships.

### 2. When to build stage 2

The statistic is the median time stage 2 would save per group, over the
pairs defined in "Success criterion and non-goals": for two jobs, at most
the shorter job's span plus one resume interval. The lead can compute it
for the twin pairs now from task events, client.toml and
the lead's statement of each worker's engine, and for stage 1 groups once
they exist, with the same pair rule. A ratio of stage 1 to stage 2 time is
not used, because it mostly measures how equal the two spans are.

1. Build stage 2 when the median saving over the twin pairs is above a
   limit the owner sets, for example 30 minutes, and check again with the
   median over the first 20 stage 1 groups, both with the pair rule
   (recommended), each reported with the number of pairs it rests on.
   Cost: the owner picks the limit; the 30 minutes is a placeholder, not
   derived from anything. If most twin pairs overlapped, the twin median
   rests on few pairs.
2. Build stage 2 when the median stage 1 group span exceeds a fixed limit,
   such as the time the trial allows for one round. Cost: the owner picks
   the limit, and it ignores how much stage 2 would save.
3. No wall-time trigger; build stage 2 only if question 3's answer
   requires it. Cost: every group takes the sum of its jobs for as long as
   groups are in use.

### 3. Whether stage 1's attempts are independent enough

A worker can read another job's work through git, the filesystem (an
earlier job's whole transcript, and in stage 2 a running sibling's) and the
server (section 3, "Attempts are not independent"). Neither stage closes
any of the three routes, and the existing twin pairs have the same
exposure.

1. Accept stage 1 with controls (recommended): `slot` and `started_at` on
   every attempt, the lead alternating the worker order between groups,
   and `sibling_refs` on every attempt with section 3's reopen condition.
   Cost: a comparison can favour the later slot, and `sibling_refs` is the
   only measure of it. It records that a sibling's id reached the
   transcript and by which route, not whether the worker used the
   sibling's work. The reopen condition does not count the server route:
   a later worker that reads an earlier slot's handoff through
   `list_handoffs` records only `server`, as one that called `get_task` to
   orient does. A bare `git fetch` records `other` without any read of
   the sibling's work, so the condition can fire on routine fetches. It
   misses a read whose input and output both lack
   a sibling job id (`git log --all` without decoration, `git show <sha>`).
2. Option 1, and remove an ended slot's worktree and `trajectory/` before
   the resume pass starts the next slot. Cost: it narrows the filesystem
   route in stage 1 only, not git or the server, and not in stage 2.
   `worker.log` stays unless the option also removes it, and a Claude
   Code worker's saved session stays unless the worker command gets
   `--no-session-persistence` (section 3). The
   earlier trajectory is deleted before the gc retention, and for a project
   not opted in to training the server has no copy, so it is lost.
3. Require per-job isolation (a separate user or container per job, with
   no access to the profile's MCP servers, and the server refusing worker
   reads and writes of an open group) before the trial uses groups. Cost: a
   sandbox design that does not exist and is not part of this one; the trial keeps twin tasks, with the same exposure, until
   it ships.

### 4. How much ranking `select_attempt` requires

1. Default to `[[chosen], [every other accepted attempt]]`, and require a
   ranking that lists every accepted attempt when a group has three or
   more accepted (recommended). Cost: one more refusal path, which a group
   of two never meets; the lead ranks the larger groups.
2. Always default. Cost: with three or more accepted attempts, every one
   but the chosen lands in one tied tier, so no DPO pair forms among them
   and `groups.jsonl` records no order among them.
3. Always require a ranking of every accepted attempt. Cost: the lead
   lists the attempts on every selection, including groups of two, where
   the default is already a full ranking, and the refusal path applies to
   every call.
