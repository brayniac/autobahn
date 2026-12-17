---
status: open
opened: 2026-12-14
updated: 2026-12-17
task: AB-518
branch: task/ab-518
prs: []
---
# Attempt groups: one task, several workers, one base, a recorded choice

## Goal

Let a lead dispatch one task to several workers from one base commit with
one prompt, and record which attempt won and why, so that a model trial no
longer needs a twin task per problem and the attempts become preference
data. Design only in this entry; the implementation tasks are listed in
`docs/attempt-groups.md`.

The first draft (224f4bc) ran jobs concurrently under a group lease. Its
design review returned fix first, which led to the two-stage design
(7c80f6e). The second review of 7c80f6e also returned fix first. Its
findings changed stage 1: group calls refused while the task is leased
(new task events after a job's claim make the client's lease check report
the lease lost, `lease.rs` `allowed`); server-side slots filled by the
claim; a client group file holding the rendered prompt, so a client
upgrade mid-group does not change it; refusals of other claims and of
`done` while a group is open; `prepare`'s handoff-derived inputs taken from
the group. Its finding that pi system prompts differ per job directory was
disputed: the client replaces the worktree path with `/workspace` before
upload (`WORKDIR_PLACEHOLDER`, `dispatch.rs:113`, applied at
`dispatch.rs:3090-3091`). The third review of 43f7a85 returned fix first:
a group job could not re-claim a lapsed lease, and a slot whose job ended
without a handoff had no state. Both are answered with server-side slot
transitions; the branch name now carries the group id.
Reviews 4 (17e7701), 5 (cdbe56d) and 6 (7a22130) each returned fix first
on narrower points, answered in cdbe56d, 7a22130 and the commit after it:
releases made before a worker ran carry `job_outcome` (`canceled` or
`not_started`), so a canceled slot is not re-run and a failed start is
left for the lead; only a release by the lease holder (`mine`,
`tasks.rs:747`) moves a slot, so a lead's forced release cannot send a
running job's slot back to `planned`; a slot left `claimed` with no lease
and no live job stops the resume pass and is reported by `job_status`; the
resume pass records every dispatch error in the group file.
The lead's review of 231e7ec (base 9504eb3) returned fix first with
twelve findings, answered in the commit after it: a group cancel
(`cancel_job(<group id>)` and an `abandoning` group state applied when the
lease ends) closes the race between a job-id cancel and `abandon_group`;
stage 1 attempts are not independent, since a later job can fetch an
earlier slot's branch, so attempts carry `slot` and `started_at` and this
is an owner question; the group file is deleted when `create_group` is
refused and a retry with other arguments is refused; the group stores the
repository URL and each job finds its remote by it; the server refuses a
first slot claim while another slot is `claimed`; abandoned groups with a
selection are exported; the DPO pass requires `is_good` on the chosen side;
the `jobfiles::SCHEMA` bump's effect on every job and stage 2's forced
release are stated. The review of that commit (f6f0a18) returned fix
first: a plain `SCHEMA` bump would mark recovered schema-2 single jobs
`stage1_owned` (`jobfiles.rs:402-409`), so only group jobs get schema 3;
`state.json` already has a `slot` (`jobfiles.rs:207`), so the group slot
is `group_slot`; a pending abandon is applied by every transaction that
clears the lease, `update_task` and `complete_task` included
(`tasks.rs:411-423`, `840-845`); `create_group` answers a known group id
first and the client deletes the file only after a refused first call; a
finished group's file does not block a new group; a group needs a
repository URL.
The review of 870fe02 returned fix first: `add_group_jobs` gets a
`request` id, because a repeat after a lost response would add slots twice
(`tracker.rs` sends such a call again only if unsent); at most one group
per task is `open` or `abandoning`; a first slot claim is refused while
`lease_actor_id` is set even when lapsed (`tasks.rs:620-626` takes over a
lapsed lease); an older client's `settle_interrupted_dispatch`
(`dispatch.rs:929-931`) does recover a schema-3 job in `dispatching`, and
the `not_started` default covers it; `release_task` gains `job`; a group
file stores its hashes; the stage 1 versus stage 2 decision can use the
twin jobs' recorded durations now.
The review of 74ad586 returned fix first on consistency: the stage 2
decision text is aligned across sections (the review of feadcce found one
section still out of line), with the stage 1
estimate including the resume interval (default 5 minutes,
`config.rs:297`) and per-job overhead; `add_group_jobs` answers a known
`request` first and the client's handling of the id is stated; group-file
writes take a lock of their own; `create_group`, `add_group_jobs` and a
first claim all test whether `lease_actor_id` is set.
The review of feadcce returned fix first on one item: the stage 2
decision input was stated two ways, and the attempt records cannot give a
job's full span. The input is now each twin job's span from its
`task_claimed` event (`agent.session_id` is the job id) to its first
release or handoff, from `events.at`. `select_attempt` and the replace
rules also test `lease_actor_id`; `wait_job` on a group returns when the
group needs the lead; the group lock file's lifetime and a pending
`request` with other arguments are specified.
The worker's self-review of e2ba566 returned nothing blocking. Its four
text findings are answered in 328e812: a twin job's span also ends at a
`lease_expired`, a `task_completed` or another session's claim;
`abandon_group` tests `lease_actor_id` like the other group calls; `wait_job`
with `interval_minutes = 0` waits while a job runs.

Who ran the reviews: the lead ran the reviews of 231e7ec and e12d5bb.
They are recorded on AB-518 as attempt reviews by the lead's actor
with verdict `reject`: review 01a2761c-24a7-73f9-8b85-57e199a01f14 of
attempt 01a27615-a9f0-7434-ad78-0b2e99faab51 (231e7ec), and review
01a2765d-5abb-7471-8e86-a346ae9a9f0b of attempt
01a2763b-001e-7241-9abc-8d4929b40d94 (e12d5bb) (`list_attempts AB-518`). The others were self-reviews: `/cs:review` design
rounds that the worker session started on its own head, answered in the
commit after each.

The lead's review of e12d5bb returned fix first with five findings,
answered in fa993c7:

- The owner questions had no options. Each now has two or three options,
  the recommended one first, with the cost of each.
- Independence covered only git. A worker also reaches other jobs through
  the filesystem (job directories are siblings, `jobfiles.rs:616-617`; the
  worker gets its own as `AUTOBAHN_JOB_DIR`, `dispatch.rs:1182`; no
  sandbox, `shared_state.rs:9-10`; gc keeps ended jobs' trajectories,
  `gc.rs:20-38`) and through the server's handoff and attempt reads. The
  claim that stage 2 removes the cause is dropped. File permissions do not
  help, because every worker runs as the same user. Detection was added
  instead: each group attempt records `sibling_refs`, the other jobs' ids
  found in its trajectory, searched by the client because the server keeps
  no trajectory for a project not opted in (`training.rs:414-467`).
- Two claims about worker actors were uncited, and one was wrong: worker
  actors are not held. `token-create --worker` only sets `can_accept`
  false (`crates/autobahn-server/src/main.rs:126-131`, `382`), so a worker
  token can force a release. Stage 2's recovery still does not force the
  release, now because it cannot see its siblings, and the server refuses
  that force from a group job's actor.
- This entry did not say who ran each review (above).
- A `finished` group with no selection had no `abandon_group` or
  `cancel_job` transition. `abandon_group` there is applied at once with
  no lease and refused with one; `add_group_jobs` reopens it, as before.

The worker's self-review of fa993c7 returned fix first with ten findings,
answered in the commit after it:

- The server route also runs through the Claude Code profile's MCP
  servers, as the profile's actor (`docs/design.md:1231-1236`), so
  refusing worker-token reads does not close it. A worker's `cancel_job`
  on a group is refused, since it would abandon the group with the
  client's own token.
- `sibling_refs` matched on routine `get_task` calls, whose history
  carries every claiming job's id (`tasks.rs:653`). Matches now record
  their source (`server` or `other`), the reopen condition counts `other`
  matches among attempts in slot 1 or later, and `null` means the search
  did not run. Sibling ids come from the state directory's `state.json`
  files, so an outage at the job's end does not empty the list.
- The stage 2 trigger was a ratio of stage 1 to stage 2 time, which
  mostly measures how equal the spans are. It is now the time stage 2
  saves, at most the shorter span plus one resume interval.
- Owner question 3's option 2 leaves `worker.log` and Claude Code's saved
  session; its cost says so.
- Stale text: `abandon_group` with a lease set, `get_group`'s fields, the
  reason for the finished-group refusal, and stage 2's build condition.

The worker's self-review of 33015ff returned fix first with nine findings,
answered in the commit after it:

- The stage 2 saving is an upper bound: it holds only for two workers
  with their own `max_jobs` capacity and their own inference engines.
  Same-worker pairs are left out of the median, overlapping twin pairs
  are reported apart, and stage 1 groups use the measured span.
- `source` had no rule per trajectory format. `server` is now a tool
  result from an MCP server named in `autobahn_mcp_servers`; text that
  is not a tool result, and pi MCP calls until a fixture exists, are
  `unclassified`.
- The profile route allows writes too (`abandon_group`, `review_attempt`);
  the client's `cancel_job` refusal already exists
  (`crates/autobahn-client/src/mcp.rs:292-301`, `470`) and covers only
  that client.
- Stale or wrong text: the `abandon_group` row's reason, the
  `refuse_in_worker` citation, the ratio bound, option 2's `worker.log`
  wording, and this entry's citation of the lead's reviews.

The worker's self-review of a0b499c returned fix first with four findings,
answered in the commit after it:

- The stage 2 pair set was stated two ways and needed data task events do
  not carry. It is now defined once: pairs on workers that could run at
  once (different workers, or one with `max_jobs` unset or at least 2,
  `config.rs:521-526`) and do not share a local engine; overlapped and
  excluded pairs are listed beside the median.
- `sibling_refs` sources contradicted each other on subagent results and
  listed only some pi tools. Every tool result not from a listed MCP
  server is `other`; `unclassified` is text outside tool results or an
  unparsed format; the reopen condition counts both.
- `autobahn_mcp_servers` is in implementation task 3, with its placement
  and its refusal by older clients (`config.rs:81`).
- The `max_jobs` citation now points at the field's definition.

The worker's self-review of 96eb82e returned fix first, answered in the
commit after it:

- No autobahn record names a worker's inference engine (`WorkerConfig`,
  `config.rs:473-576`), so the lead states it beside the median. The
  pair rule also requires one machine, covers groups of three or more
  jobs and twin tasks dispatched more than once, and names the source of
  each input.
- `sibling_refs` records each sibling id once, with the source of its
  first appearance (changed again after the next review, below).
- The per-worker `autobahn_mcp_servers` override rests on `command`, not
  on `env`, which copies named variables from the client's environment
  (`dispatch.rs:721-727`).
- pi's rule is written from a captured session in task 3, and the search
  does not ship for pi without it.

The worker's self-review of 7a2f7b7 returned fix first on two findings,
answered in the commit after it:

- The twin attempts sampled on 2026-12-14 (`list_attempts`) have
  `job_id` null, since migration 0017 added it, so matching jobs to
  workers by `job_id` alone found none. The match fell back to the
  attempt's handoff (replaced after the next review, below).
- Sourcing by first appearance hid a later `git fetch` of a sibling
  branch after a `get_task` call, so the reopen condition could not fire
  in the case it measures. Each entry now lists every source the id
  appears in; a restatement of an id already seen in a tool result is not
  `unclassified`.

The worker's self-review of 5db2f79 returned fix first on two findings,
answered in the commit after it:

- The handoff fallback matched nothing: a handoff's `agent.session_id`
  holds the job id only from 9504eb3 on (`supervisor.rs:1511`; it was
  `None` before), so older attempts' handoffs carry none. The pair rule
  now identifies a job's worker by its `task_claimed` event's `agent`
  and `model` (`dispatch.rs:1029-1034`), which every dispatched job has.
- A tool call's input naming a sibling id after a `get_task` call was
  recorded only as `server`, so a `git show` of a sibling's branch went
  uncounted. A new source, `input`, records it, and the reopen condition
  counts it.

The worker's self-review of 6414588 returned fix first on two text
findings, answered in the commit after it: owner question 3's option 1
now says the reopen condition does not count the server route (a read of
an earlier slot's handoff through `list_handoffs` records only `server`)
and can fire on a bare `git fetch`; the pair rule uses the smallest
`max_jobs` among entries sharing an agent and model, and lists apart a
claim with no model, no machine, no session id (claims before f0bd421) or
no matching entry. Migration 0017 is commit 9ac41e4.

The worker's self-review of 9948512 returned fix first on one finding,
answered in the commit after it: a re-claim after a swept lease (from
9504eb3, `lease.rs:392-394`, `476`) followed a `lease_expired`, which
ended the span, so the span now ends at the first end event after the
job's last claim. A firing of the reopen condition is read by the lead
before question 3 is asked again. The rule that lists apart a pair with
no matching client.toml entry now applies only to same-worker pairs.

The worker's self-review of 80808dc returned nothing blocking. Its three
recommendations are applied in the commit after it, which no review has
read: a span containing a `lease_expired` is listed apart; a
`lease_renewed` with another session id ends a span; the lead records
what it finds in a matching trajectory at review time, since gc may have
removed the trajectory by the 20th group.

The lead's review of 09fc167 found nothing blocking; its two text
findings are fixed in 2b9d758. The owner approved the design on 2026-12-14
with the recommended option on all four questions ("Decisions"), and set
the stage 2 limit at 30 minutes of median saving per group.

Implementation task 1, the server (AB-535, branch `task/ab-535`), is
done on its branch: migration 0018
(`crates/autobahn-server/migrations/0018_attempt_groups.sql`),
`crates/autobahn-server/src/service/groups.rs`, and the group rules in
`tasks.rs`, `handoffs.rs` and `training.rs`. The design text moved into
`docs/design.md`, "Attempt groups", with an "As built" subsection for what
the implementation settled; `docs/attempt-groups.md` is a pointer.
`crates/autobahn-server/tests/groups.rs` has 24 tests: each refusal of
sections 1 and 4, every group-state transition of section 2's table
(`abandoning` cleared by each of release, forced release, sweep,
`update_task`, `complete_task` and a repeated `abandon_group`), the first
claim of the next slot refused between a job's cancel and its release,
and newest-handoff queries skipping a group handoff. The tests for
`latest_handoff`, attention's open questions, the first-claim lease check
and the pending abandon in the sweep and in `complete_task` were each seen
red with the code removed. Migration 0018 was applied to a copy of a
current server database (migration 17, 188 tasks): `integrity_check` ok,
`foreign_key_check` empty, every existing handoff and attempt with a null
group. A review of 1b06923 found that a release with neither `job` nor a
handoff session id stored the slot holder's handoff without a group, so it
became the next slot's prompt handoff; 65ff6f3 passes the resolved job id.
The same commit refuses a job's re-claim of its slot of an abandoned group
with the group's state, and adds a test that a forced release naming a
slot's job leaves the slot claimed. Each of the three tests was seen red
with its code reverted. Outcome open: implementation tasks 2 to 8.

Implementation task 2 (AB-536, branch `task/ab-536`) is done on its branch:
`select_attempt`, `list_groups` and `get_group` in
`crates/autobahn-server/src/service/selections.rs`, the three tools in
`mcp.rs`, the `catch_up` kinds in `attention.rs`, and tests in
`crates/autobahn-server/tests/groups.rs`. What the implementation settled is
in `docs/design.md`, "As built: choosing and the reads". A review of
3bcf087 found that a selection of none after a selection of an attempt left
that attempt's commit as the task's current handoff. The lead decided that
none means no attempt goes forward, so it now writes a handoff at the group's
base when the earlier selection's handoff is still current; a newer handoff
is left alone. The same review added the refusal of a selection while the
task has another open or abandoning group.

Follow-up AB-557 (branch `task/ab-557`): `select_attempt` now refuses a
group older than the task's newest group (`groups.rs`, `newer_group`),
ending the error with what to do next (`select on <id>`, or `select on <id>
once it ends` for an `open` or `abandoning` group), and `add_group_jobs`
refuses to reopen an older `finished` group under the same rule. A newer
group that never ran (`abandoned`, with no attempt, and whose every
remaining slot is `canceled`) is ignored. `task_group` (`groups.rs`) is
also ordered by `rowid`, as `newer_group` is, but `get_task` still shows a
newest group that never ran, which `select_attempt` refuses. AB-536's review showed that a selection of none on an earlier
group wrote a handoff at that group's base although a later group's attempts
built on its chosen commit; the 2026-12-15 review of 41fca6d changed the
rule to ignore never-ran abandoned groups and block reopening older
finished groups. The same change adds tests for the `group_id IS NULL`
clause of `base_handoff`'s current-handoff query, the task filter and
`rowid` ordering of `newer_group`, the never-ran exception and its refusal
cases, and the `add_group_jobs` refusal.

Implementation task 3 (AB-537, branch `task/ab-537`), the client, is done on
its branch: `crates/autobahn-client/src/groups.rs` (the group file, dispatch,
resume pass, cancel, sweep), `sibling_refs.rs` (the trajectory search), and
the changes in `dispatch.rs`, `supervisor.rs`, `lease.rs` and `jobfiles.rs`
for a job's slot. Server migration 0022 adds `default_branch_commit`, an
addition to the task made after the design merged. What the implementation
settled is in `docs/design.md`, "As built: the client". The tests are in
`crates/autobahn-client/tests/supervisor/groups.rs` and in the two new
modules. One of them found that the second job's own `git fetch` recreated
the first job's remote-tracking ref, which the first job's end had deleted;
dispatch now deletes the group's tracking refs after its fetch.
A review of `55e1a2da` on 2026-12-15 returned fix first; `c666941` answered
its findings: the resume pass now retries pending attempt uploads of its
group's finished jobs (`Dispatcher::resume_pending_attempts_for` under
`running_resume_policy()`) and `group_view` warns while any finished job
still has a pending release or attempt upload; `GroupFile` and `<id>.lock`
record `server` so `sweep` and the resume pass skip another server's files
and `dispatch` and `cancel_group` refuse them; `dispatch_next` (and the
first `dispatch(task, workers)`) returns the group view when a concurrent
resume pass started the slot first; five new tests in
`crates/autobahn-client/tests/supervisor/groups.rs` cover those fixes plus
the `start_slot` same-group refusal exemption and a cancel landing at
`group_pass_before_dispatch` (each seen red under mutation); stale text in
`docs/design.md` and `README.md` was corrected. A second review of `a0d3116`
on 2026-12-15 returned fix first; `74a9ea6` answered its findings:
`dispatch_next` now returns the group view on a `Refusal` only when the
named job fills the requested slot (fixing a regression where a previous
slot still in `uploading` caused `dispatch(task, group)` for the next slot
to return `Ok` with nothing dispatched; new test seen red at `a0d3116`);
`resume_groups` logs skipped-server group files once per `(group, server)`
at `warn` naming both URLs and empty-`server` messages report that the file
records no server; `group_view` warns on jobs with `attempt.rejected.json`;
and `allow_claimed` was removed from `dispatch_next` because `has_claimed &&
running_here` plus the slot-matching refusal check cover live slots while
refusing stalled ones. Merging `origin/main` (which added migrations
`0020_doc_sections_fts.sql` and `0021_project_merge.sql`) moved this
branch's migration to `0022_attempt_default_branch.sql`.

Implementation task 4 (AB-538, branch `task/ab-538`), the client's re-run
and added slots: `Dispatcher::add_slots` in
`crates/autobahn-client/src/groups.rs`, reached by `dispatch` with `group`
and `workers` (and `replaces`). The `add_group_jobs` request id is kept in
the group file's `pending_add` until the server answers. Tests in
`crates/autobahn-client/tests/supervisor/groups.rs`:
`a_rerun_slot_replaces_a_failed_one`, `slots_are_added_to_an_open_group`,
`adding_a_slot_checks_the_prompt_length_first`,
`a_lost_add_group_jobs_is_repeated_with_the_same_arguments`, and
`dispatch_refuses_invalid_group_argument_combinations`.

Follow-up AB-593 (branch `task/ab-593`), from the lead's second review of
AB-557 on 2026-12-15: the group reads agree on one order and the refusals
say where to go. `list_groups`
(`selections.rs`) orders by `g.rowid DESC` instead of
`created_at DESC, g.id DESC`, so it lists in insertion order as
`task_group` and `newer_group` read them, whatever the clock does and for
groups created in the same millisecond. `select_attempt` on an abandoned group with no attempt now names the earlier
group that takes a selection when the task has one and no live or newer
counting group (`newer_group`) blocks it (`earlier_selectable_group`,
`groups.rs`: the newest earlier group that is `finished` or `abandoned`
with an attempt, checked against `newer_group` so an ended-but-unrecorded
group never points at a group `select_attempt` would then refuse), and the
`add_group_jobs` refusals for an older `finished` group end with the next
step, as `select_attempt`'s have since AB-557: `select on <id>`,
`select on <id> once it ends`, or `select on <id> once its attempt arrives,
or start a new group` (`next_step_after_newer_group`). Tests:
`a_group_that_never_ran_names_the_earlier_group_that_selects`,
`list_groups_orders_by_insertion_order` and
`add_group_jobs_refusing_an_older_finished_group_says_what_to_do_next` in
`crates/autobahn-server/tests/groups.rs`, each seen red with its own change
reverted. The tool descriptions in `mcp.rs` and the design text in
`docs/design.md`, "Attempt groups", carry the same wording.

## Prior work

- `docs/design.md` "Exporting" already says same-prompt pairs cannot come
  from the client, because each job's handoff goes into the next job's
  prompt. The design removes that cause for jobs in one group.
- `2026-11-30-concurrent-dispatch-warnings.md` (shipped) and AB-193 (open)
  cover branch-config warnings between concurrent jobs. Stage 1's group
  jobs do not overlap; stage 2's do, so AB-193 is a dependency of stage 2.
- No `no-go` entry covers multi-worker dispatch. `grep -rli 'twin\|several workers' docs/journal/`
  matches three entries on 2026-12-14, each incidentally ("contextWindow"
  contains "twin"; the memory-growth no-go says "several workers were").

## Decisions

- Client, as built (AB-537): the resume pass stops for a group only on a
  typed refusal (`dispatch::Refusal`) and retries every other error, because
  a refusal repeats until someone changes the configuration, the task or the
  repository. pi's `codemode` result counts as `server` only when every call
  its script made was to a listed server, so a mixed script is over-reported
  as `other`. Following the 2026-12-15 review (lead decision), the resume
  pass retries pending attempt uploads of its group's finished jobs itself,
  and `group_view` warns while a finished job is unsettled, so the lead gets
  a signal while the server is down as well as automatic recovery once it
  returns.

The owner approved the design on 2026-12-14 and answered its four
questions with the recommended options (`docs/attempt-groups.md`, "Owner
decisions"): stage 1 first; stage 2 when the median saving per group
exceeds a limit the owner sets, which is not set yet; stage 1 accepted with
controls (`slot`, `started_at`, alternating worker order, `sibling_refs`);
a full ranking required only with three or more accepted attempts. The
owner set the stage 2 limit at 30 minutes (recorded with AB-535).

- Server, as built (AB-535): an extra table, `group_requests`, keeps each
  `add_group_jobs` request with its arguments and added slots, because an
  abandon deletes planned slots and a repeat must still be answered. A
  group becoming `finished` records no event, since it can happen on an
  attempt upload while the job holds the lease and the client's lease
  check reads any unexpected event as a lost lease. A release's
  `job_outcome` decides the slot's move even when the release carries a
  handoff, because the paths that send it (failed starts, cancels) may
  carry a failure handoff.

- Two stages. Stage 1 runs a group's jobs one after another, each under the
  ordinary task lease, so leases and task locks do not change, and
  recovery (S1-S13) changes only in that a re-claim carries the job's group
  and slot. Stage 2 (concurrent jobs under job leases) is designed in outline
  and built only if the owner decides stage 1's wall time or its order
  effects are a problem; the wall-time input is the twin pairs' task
  events. Reason: the design
  review of 224f4bc found that concurrent jobs under a group lease break
  recovery in four ways (a shared task lock blocks a finder's recovery,
  `supervisor.rs:618-622` and `4738-4760`; a swept job lease has no
  re-claim; S1's history check has no job counterpart; the lead's actor
  could still write as the holder).
- Group handoffs are never the task's current handoff, so the next job of
  the group starts from the group's base with the group's prompt; every
  newest-handoff query skips them.
- A `handoff: latest | none` argument, required as `none` when `base`
  differs from the latest handoff's commit, so the prompt never describes
  work the worktree lacks.
- Each group job's branch is `task/<ref>-<group id>-<job id>` from the base commit; no
  group job pushes to `task/<ref>`.
- `select_attempt` is separate from `review_attempt`, ranks accepted
  attempts in tiers (a first tier of more than one is a tie), and writes
  the task's current handoff directly. It deletes nothing; `complete`
  deletes the not-chosen branches, so a later selection can still name any
  attempt.
- Group attempts leave the existing `dpo_attempts.jsonl` pass, which would
  otherwise pair replaced and failed attempts (`dataset.rs:267-269`), and
  get a pass driven by the selection.
- No per-job seed or temperature: neither `pi --help` nor `claude --help`
  offers one (checked 2026-12-14). Reopen condition in the doc, section 6.
- No linking of existing `trial-twin` tasks: twins differ in ref, title and
  body, so they share no prompt and cannot form a group or a pair.
- Newer-group rule (AB-557, lead 2026-12-15): `select_attempt` refuses a
  group older than the task's newest group (`rowid` order, matching
  `task_group`), except that a newer group that never ran (`abandoned`, no
  attempt, and every remaining slot `canceled`) is ignored so a group
  created by mistake does not trap an accepted earlier attempt behind a
  third group. `add_group_jobs` refuses to reopen an older `finished` group
  under the same condition, so it cannot run jobs whose attempts can never
  be selected.

## Ruled out

- No task lease while a group runs: every check that keeps a second actor
  off a task reads `tasks.lease_actor_id`. Reopen if those checks move to a
  per-job lease table that a task-level check no longer needs.
- One task-lock description shared by a concurrent group's supervisors: a
  finder's recovery takes the lock through a new description and marks
  its lease lost after 60 s (`supervisor.rs:618-622`, `4738-4760`). Reopen
  if recovery stops taking the task lock.
- Re-rendering the prompt for each job and comparing hashes: `TPL_TAIL`
  changes between client releases, so a group spanning an upgrade could
  never finish. The rendered text is stored instead. Reopen if the prompt
  template gets a version that is fixed across client releases.
- In stage 1, holding the task out of review until the last job ends: each
  job is an ordinary job and moves the task as today; the group's state
  says whether the group is complete, and `complete_task` to `done` is
  refused while it is `open` or `abandoning`. Reopen if leads act on a task in `review`
  before its group finishes, despite the refusal of `done`.
- In stage 1, pushing group jobs to a ref outside `refs/heads/` to hide
  earlier slots' branches from later workers: `git ls-remote` and a fetch
  by name still reach them, and every reader of `code.branch` assumes a
  branch (`docs/attempt-groups.md` section 3). Reopen if the first stage 1
  trajectories show a worker reading an earlier slot's branch.
- Group dispatch for experiment tasks: park and resume re-dispatch one job.
  Reopen when a model trial compares experiment workers.
- Per-group job directories with mode 0700 to hide one slot's files from
  another: every worker runs as the same user, so permissions do not
  separate them (`docs/attempt-groups.md` section 3). Reopen if workers run
  as separate users or in containers.
- The server refusing a worker actor's reads of an open group's handoffs
  and attempts: a Claude Code worker also reads through the profile's actor,
  so it does not close the server route on its own (section 3). Reopen if
  workers lose access to the profile's MCP servers.
- Relying on a client restart or `autobahn-client service` to retry a group
  job's failed attempt upload: an MCP client retries pending attempts only at
  start, so the group's remaining slots would never begin without a service
  or restart. Reopen if MCP clients run the periodic pending-attempt pass
  for every job on their own.
- Ignoring a newer group in `newer_group` (AB-557) because it has no
  attempt alone: an attempt upload can arrive after the group is abandoned,
  so a newer group is ignored only when it is `abandoned`, has no attempt,
  and every remaining slot is `canceled` (`groups.rs`, `newer_group`).
  Reopen if the server refuses late attempt uploads for abandoned groups.

## Left to do

- All 8 stage 1 implementation tasks (`docs/design.md`, "Attempt groups",
  "Implementation tasks") are implemented: task 1 (AB-535), task 2 (AB-536),
  task 3 (AB-537), task 4 (AB-538), task 5 (AB-539), task 6 (AB-540), task 7
  (AB-541), and task 8 (AB-542).
- Compute the first median saving over the twin pairs and compare it with
  the owner's 30-minute limit.

## Task 5 (AB-539): client `select_attempt` and `complete`'s group branch deletes

`autobahn-client` adds `select_attempt` (`crates/autobahn-client/src/lib.rs`,
`crates/autobahn-client/src/mcp.rs`), forwarding to the server's
`select_attempt` with `SelectionAck` shared via `autobahn-types` (re-exported
from `autobahn_server::model`), defaulting `agent` to the client's `--agent`,
taking Codex's `_meta["x-codex-turn-metadata"].model` over the `model`
argument, refusing in a dispatched worker (`refuse_in_worker`), and deleting
no branches.

`complete` with state `done` (`crates/autobahn-client/src/complete.rs`,
`Client::cleanup` and `Client::group_plan` in `lib.rs`) reads the task's
groups via `list_groups` and `get_group`, ignoring newer groups that never ran
(matching the server's `newer_group` rule in AB-557). Single-task branch
cleanup excludes `task/<ref>-<group id>-<job id>` branches
(`is_group_branch` / `is_single_task_branch`) so an unselected or unmerged
group branch is never deleted by the `task/<ref>-*` pass. When the newest
counting group has no selection (or group reads fail), all group branches and
worktrees are kept with warnings. When a selection chooses an attempt, the
chosen branch is deleted only when in the default branch (ancestor,
`merge-tree` or merged GitHub PR); not-chosen group branches across all groups
of the task (deleted remotely with `--force-with-lease=<branch>:<attempt
commit>`, locally when at or an ancestor of the recorded commit or in the
default branch, and clean job worktrees including detached HEAD worktrees
under `state/jobs/<job id>/worktree` left by `forget_group_branch` whose
detached `HEAD` does not carry unpushed commits beyond the attempt) are
deleted only once the chosen branch is in the default branch (or when the
newest selection chose no attempt, `chosen: null`). Remote group branch
deletes are reported in `Cleanup.deleted_remote_group_branches`.

Tests are in `crates/autobahn-client/tests/complete.rs`,
`crates/autobahn-client/tests/worker_guard.rs`,
`crates/autobahn-client/src/complete.rs` and
`crates/autobahn-client/src/mcp.rs` (plus the tool-table row in
`plugins/autobahn-skills/skills/autobahn/SKILL.md` checked by
`tests/skill.rs`). Nine mutation checks each failed their target test:
removing `refuse_in_worker("select_attempt")?`, ignoring `codex_model`
metadata, treating an unselected newest group as `chosen: None`, skipping the
`!chosen_merged` gate, letting `is_single_task_branch` match group branches,
deleting a not-chosen remote branch whose tip moved since the attempt,
disabling `group_never_ran`, skipping detached group worktrees, and deleting
the chosen remote branch without checking `in_default`.

## Task 6 (AB-540): export

`training-export` writes `groups.jsonl` and takes group attempts out of the
plain `dpo_attempts.jsonl` pass (`crates/autobahn-server/src/dataset.rs`,
`write_group`). Pairs come from the newest selection: a higher tier against a
lower one, or a ranked attempt against a rejected attempt that succeeded and
was not replaced; the chosen side must pass `is_good`. Tests are in
`crates/autobahn-server/tests/groups_export.rs`, plus the pi system prompt
test in `crates/autobahn-client/src/dispatch.rs`. The plain-pass exclusion was
checked by removing it: two of the new tests failed.

Not done: `--raw-trajectories` (the design lists it for `groups.jsonl`);
`groups.jsonl` has no `prompt_template` version beyond the worker template of
the first attempt, and `attempts[].replaced_by` is the replacing job's id.
Reopen: when a consumer needs the raw trajectory text.

Review fixes: a member whose prompt holds text by an excluded model blanks
the group's top-level `prompt`; a group with no stored attempt (run while
opted out, opted in later) is skipped as `groups: no stored attempts`; pairs
are made highest tier first before the per-prompt cap. Mutation checks:
deleting `&& !replaced`, the `training_groups` opt-in clause, the
`prompt_withheld` blanking, the `sibling_refs` export and the plain-pass
`group.is_none()` filter each fail a test. Not tested: `training_withheld`
(no public setter outside a project merge).

## Task 7 (AB-541): the task page

The task page (`/t/KEY-N`, server-rendered from
`crates/autobahn-server/templates/web/task.html`, view types in
`crates/autobahn-server/src/web/mod.rs`) has an "Attempt group" section for a
task with a group: base and state (with the abandon reason), each slot with
worker, model, attempt, outcome, verdict and branch, and the selection with
its tiers once made. A task without a group renders as before. The Handoffs
list still does not mark group handoffs; that was left out.

Tests are in `crates/autobahn-server/tests/web.rs`: they assert against the
`<section id="group">` slice only, because the same attempt ids, models and
branches also appear in the Handoffs, Attempts and History sections.
Mutation checks: replacing `verdict`, `model` or `branch` in
`GroupView::new` with `None` each fails
`task_page_shows_the_attempt_group_and_its_selection`. Also covered: two
tiers, a tie, no choice (`Chosen: none`), an unreviewed attempt, a re-run
slot (`re-runs <job>`) and an HTML-escaped abandon reason. After abandon the
re-run slot is not listed (only the replaced slot shows), so the re-run row
is asserted before the abandon.

## Task 8 (AB-542): delegate and lead skills for groups

Updated `plugins/autobahn-skills/skills/delegate/SKILL.md`,
`plugins/autobahn-skills/skills/lead-suspend/SKILL.md`, and
`plugins/autobahn-skills/skills/lead-resume/SKILL.md` for stage 1 attempt
groups, and bumped both `plugins/autobahn-skills/.claude-plugin/plugin.json`
and `plugins/autobahn-skills/.antigravity-plugin/plugin.json` from `0.4.13`
to `0.4.14`.

- `delegate/SKILL.md` adds tool-table entries for `list_groups`, `get_group`,
  `add_group_jobs`, `abandon_group` (`autobahn`) and `select_attempt`
  (`autobahn-client`), plus section 3 ("Attempt groups") summarizing the
  workflow and all three 2026-12-14 owner rules (alternate worker order
  between groups, never merge a group attempt before `select_attempt`, and
  rank all accepted attempts when three or more are accepted) and pointing
  to `plugins/autobahn-skills/skills/delegate/references/attempt-groups.md`
  for the full procedure (group dispatch with `workers`/`samples`/`base`/
  `handoff`/`repo_url`, watching and `needs_lead` recovery — separating
  stalled `claimed` slot replacement/abandonment from `dispatch(task, group)`
  alone — extending or re-running failed slots, canceling or abandoning,
  reviewing each attempt from its lowercase-`<ref>` `code.branch`
  `task/<ref>-<group id>-<job id>` in a detached worktree without `pickup`
  including `sibling_refs` trajectory checks, calling `autobahn-client`'s
  `select_attempt` and handling newer-group and `earlier_selectable_group`
  refusals from AB-593, merging only after `select_attempt`, and letting
  `complete` delete chosen and not-chosen group branches and clean
  worktrees). Keeping the detailed procedure in
  `references/attempt-groups.md` keeps `delegate/SKILL.md`'s body under
  Antigravity's 24,000-byte skill load limit (`agy plugin validate` initially
  warned at 31,602 bytes before the split).
- `lead-suspend/SKILL.md` and `lead-resume/SKILL.md` add `list_groups` and
  `get_group` (plus `select_attempt`, `add_group_jobs`, `abandon_group`, and
  `cancel_job` in `lead-resume`), an `## Attempt groups` handoff template
  section recording group state, per-slot jobs/branches/outcomes/reviews,
  `sibling_refs`, selection status, and the latest slot-0 worker for
  alternating order, and resume steps for open, unselected, and
  selected-unmerged groups (redirecting attempt-group tasks before the
  single-worker later-job skip, and scoping `replaces` re-runs to `finished`
  groups).
- `crates/autobahn-client/tests/skill.rs` adds
  `every_skill_body_fits_antigravity_limit` (guarding the 24,000-byte body
  limit across every skill) and
  `attempt_group_skills_state_their_tools_and_rules`, checking the tool-table
  server bindings, core attempt-group rules, `references/attempt-groups.md`
  procedure details, and lead-resume ordering across all three skills.
- Blind-reader checks: two independent fresh `research` subagents (one during
  implementation, one during lead review) given only the delegate skill text
  accurately described dispatching a two-worker group with alternating worker
  order, watching and re-running a failed slot with `replaces`, reviewing
  both branches without `pickup`, inspecting `sibling_refs`, calling
  `select_attempt` (2 vs. 3+ accepted attempts) before merging, and cleaning
  up via `complete`. Their clarity findings and four adversarial review
  findings (stalled `claimed` slot recovery, `abandon_group` lease refusal
  wording on `finished` groups, scoping `replaces` to `finished` groups in
  `lead-resume`, and ordering the attempt-group redirect before the
  single-worker later-job skip in `lead-resume`) were folded in.
