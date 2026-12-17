# Attempt groups

Detailed procedure for section 3 of the `delegate` skill.

An attempt group runs several dispatched jobs on one task from one base commit
and one stored prompt, one after another (stage 1), each under the task's
ordinary lease. Each job pushes to its own branch
`task/<ref>-<group id>-<job id>` (with `<ref>` in lowercase; never
`task/<ref>`) and records a group handoff, which never becomes the task's
current handoff. Attempt groups do not support `experiment` tasks, and require
a repository URL (the latest handoff's `repo`, `repo_url`, or the project's
`repo`).

## 3.1 Dispatch, extend or abandon a group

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
   - If `job_status` shows `needs_lead`:
     - When a slot had `start_failures`, the resume pass stopped on a refusal
       (such as changed task text or missing env), or `[resume]
       interval_minutes = 0`: fix the cause and call `dispatch(task, group:
       "<group id>")` alone to clear the stop and start the lowest `planned`
       slot.
     - When a `claimed` slot stalled with no lease: `dispatch(task, group)`
       alone is refused because the claimed slot blocks later slots. Either
       replace the stalled job with `dispatch(task, group: "<group id>",
       workers: [w], replaces: "<job id>")` or abandon the group with
       `cancel_job(job: "<group id>")`.
4. **Extending a group or re-running a failed slot:**
   - Prefer `dispatch(task, group: "<group id>", workers: [...])` (do not pass
     `samples`, `base`, `handoff` or `repo_url` with `group`; those are set
     only when creating a group). It checks prompt length, calls the server's
     `add_group_jobs` with a `request` id saved in the group file (so retries
     after a lost response never add slots twice), and dispatches the lowest
     `planned` slot. Both modes work on an `open` group (between slots, while
     the task has no lease) or an unselected `finished` group (reopening it to
     `open`), and append new slot numbers after existing slots:
     - Without `replaces`: adds one `planned` slot per worker.
     - With `replaces: "<job id>"` and **exactly one** worker in `workers`:
       re-runs a job that failed for a reason outside the worker (gateway
       outage, full disk, lost lease, canceled slot, or stalled `claimed`
       slot with no lease). The old slot becomes `replaced` (excluded from
       selection and DPO pairs) and the replacement runs in a new slot from
       the group's base and prompt.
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
     `finished` group, it is refused while the task has a lease. Once a group
     has a selection, `abandon_group` and `cancel_job(<group id>)` are
     refused.

## 3.2 Review each attempt without `pickup`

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
   `default_branch_commit` — the remote default-branch head at job start, so
   you can see whether the default branch moved between slots — and newest
   `verdict`), and `selection`. Read each job's handoff with
   `job_status(job: "<job id>")` or `list_handoffs(task)` (group handoffs
   carry `group`).
2. Review every attempt that succeeded and is not `replaced` (failed and
   replaced attempts need no review, though they may be reviewed):
   - Fetch the attempt's `code.branch` (`task/<ref>-<group id>-<job id>`,
     lowercase `<ref>`) from the remote matching `group.repo` (usually
     `origin`) and check out its commit in a detached worktree so you do not
     disturb the main working tree or claim the task:
     `git fetch <remote> <code.branch>` then
     `git worktree add --detach <temp-path> <code.commit>`.
   - Call `review_tier` with `task`, `base` (`group.base_commit`), `head`
     (`code.commit`), and `repo_path` if needed.
   - Read `git diff <base_commit>..<code.commit>`, check every `Done` and
     `Decisions` claim in that job's handoff, run `How to verify` and the
     acceptance commands, and sort `Open questions` (section 2 steps 2–4;
     wait until the group finishes before editing the task body with
     `update_task`).
   - On attempts in slot 1 or later (including any replacement slot that ran
     after another attempt), check `sibling_refs`: `server` entries are
     expected (from routine `get_task` calls reading task history), while
     `input`, `other` or `unclassified` entries mean a sibling job id
     appeared in tool inputs, non-autobahn tool output (such as `git fetch`
     or reading a sibling job directory) or model text. `sibling_refs` is a
     signal rather than an automatic rejection: inspect that job's local
     trajectory under `<state_dir>/jobs/<job id>/trajectory/` (the same job
     directory as `job_status`'s `log` field) while reviewing (gc prunes
     uploaded trajectories after `[gc] uploaded_retention_days`, default 1
     day) to see whether the worker used the sibling's work, and record what
     you found in the `select_attempt` `reason` (or with `log_progress`).
   - Record the verdict with `autobahn-client`'s `review_attempt` (section 2
     step 5), passing that attempt's `id`, `verdict`, `claims`,
     `corrected_handoff` if needed, `tier` and `reviewer_agent_id` (or
     `no_usage_reason` / `usage`).
   - Remove the temporary review worktree (`git worktree remove <temp-path>`).

## 3.3 Select the winner (`select_attempt`)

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

## 3.4 Merge the chosen branch and complete

Only after `select_attempt` succeeds:

1. If you chose an attempt: open the pull request from the chosen attempt's
   `code.branch` (`task/<ref>-<group id>-<job id>`, lowercase `<ref>`) itself
   (not a new branch), run the pre-merge `/cs:review`, merge it into the
   default branch, and call `autobahn-client`'s `complete` (default
   `state: "done"`, with `repo_path` if needed; a trusted actor may call
   `complete` with or without holding a `pickup` lease) with a `summary`. If
   you need follow-up edits on the chosen attempt before merging, `pickup`
   now checks out the selection handoff's commit and branch; push your
   follow-up commits to that branch and merge the PR before calling
   `complete`.
2. `complete` (with `state: "done"`) reads the task's groups (ignoring newer
   never-ran abandoned groups). Once the newest counting group has a
   selection and the chosen branch is in the remote's default branch (by
   ancestor, `merge-tree`, or merged GitHub PR — including if GitHub deleted
   the branch on merge or if follow-up commits landed on the chosen branch),
   `complete` deletes the chosen branch and all not-chosen group branches
   (`task/<ref>-<group id>-<job id>`) across all groups of the task — on the
   remote (using `--force-with-lease` against each not-chosen attempt's
   recorded commit, keeping any not-chosen branch that moved with a warning),
   locally, and their clean job worktrees (including detached worktrees
   without unpushed commits beyond the attempt). Read `git.warnings` for
   anything kept and `git.deleted_remote_group_branches` for deleted remote
   group branches. If no selection exists, or while the chosen branch is not
   yet in the default branch, `complete` keeps all group branches and names
   them in `git.warnings`.
3. If `chosen` was `null`: the task is back in `ready` with its group
   branches kept in place. A first `chosen: null` selection writes no
   handoff, so the next worker sees only the task's title, body, acceptance
   criteria and existing latest handoff; record any guidance for the next
   attempt with `update_task` (or via `pickup` + `checkpoint` with
   `release`), then start a new group (alternating worker order if comparing
   workers), dispatch a single worker, or `pickup` the task. If you later
   `complete` the task as `done` while the newest selection is
   `chosen: null`, `complete` deletes all group branches as not-chosen.
