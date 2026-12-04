---
status: shipped
opened: 2026-12-04
updated: 2026-12-04
task: AB-121
branch: task/ab-121
prs: []
---
# Make every autobahn-client tool call safe to interrupt

## Goal

The owner wants to run `/mcp reconnect autobahn-client`, or have the client
killed, at any point without losing work or leaving state that needs a
manual fix (AB-121). Running jobs already survived a client exit (detached
supervisors, docs/design.md test rows 1 and 2). The open windows were the
parts of a tool call that run inside the MCP process. The task listed six
suspected windows found by reading; each is confirmed or refuted below.

## What shipped

- `crates/autobahn-client/src/faults.rs`: pause points in tool calls
  (`AUTOBAHN_TEST_PAUSE=<name>=<path>`, debug builds only).
- `crates/autobahn-client/src/checkpoints.rs`: the checkpoint record
  (`<state_dir>/checkpoints/<hex ref>.json` plus a lock file), `refusal`
  (the server's handoff rules, moved out of `Client::check_can_hand_off`),
  and `resume`, run at client start in `main.rs`.
- `lib.rs` `Client::checkpoint`: writes the record after the commit and
  before the push; a retry with the same body skips the server call when
  the newest handoff is the record's (`existing`), and a retry the
  pre-commit check refuses returns the recorded handoff
  (`already_recorded`). `Client` gains `state_dir`.
- `git.rs` `outlive_caller`: in the MCP server process each git command
  runs in its own process group with `kill_on_drop(false)`; the timeout
  kills the group.
- `dispatch.rs` `settle_interrupted_dispatch`: before taking the task lock,
  a dispatch waits up to 30 s for the recovery of an interrupted dispatch
  on the same task.
- `mcp.rs` instructions: every tool can be called again after an
  interruption.
- docs/design.md "Interrupted tool calls"; the shared-state paragraph
  corrected.
- `crates/autobahn-client/tests/interrupt.rs`: nine tests.

## Findings per window

1. `dispatch`. Refuted as stated. The MCP process never runs `git worktree
   add` or writes branch config; the supervisor's `prepare` does
   (supervisor.rs `prepare`, at 4cc3ae4). Dispatch writes `state.json` in
   phase `dispatching` before the claim (`create_ctl`), and recovery from
   `dispatching` already removed the job directory and released a claim
   the server shows (`recover_main`, `Phase::Dispatching`). What was
   missing: a retried `dispatch` refused ("is being recovered", or
   "already has a job ... phase recovering" when the start-up recovery
   held the job's lock). Tests
   `a_dispatch_killed_after_its_claim_is_released_by_the_next_client`
   (SIGKILL after the claim) and
   `a_retried_dispatch_after_an_interrupted_one_makes_one_job` (stdin
   closed after `spec.json`, before the supervisor's start). The record
   file of design.md's job-branch section is written by the supervisor,
   so it plays no part in this window.
2. `pickup`. Confirmed, needed no recovery code: a claim by the lease
   holder renews it (server `claim_task`, `OR lease_actor_id = ?1`) and the
   checkout steps are idempotent. Test
   `a_retried_pickup_after_an_interrupted_one_checks_out`.
3. `checkpoint`. Confirmed: after the push nothing was persisted, so a
   killed client left a pushed commit with no handoff and the lease held,
   and a retry after an applied `write_handoff` stored a second handoff.
   Tests `a_checkpoint_killed_after_its_push_is_recorded_by_the_next_client`,
   `a_retried_checkpoint_records_one_handoff`,
   `a_retried_checkpoint_with_release_records_one_handoff`.
4. `cancel_job`. Refuted: the cancel file is written before the wait and
   the supervisor reads it. Test
   `a_cancel_whose_client_is_killed_still_cancels`.
5. Shared-config snapshot. Refuted for the client: since AB-48 the
   supervisor takes and holds it (supervisor.rs `prepare`,
   `Snapshot::take`), and compares it in `after_worker`. design.md:653
   was stale from before supervisors. It is still lost if the supervisor
   dies, which recovery reports. Test
   `the_shared_state_report_does_not_need_the_dispatching_client`.
6. Other in-memory state in the MCP process, by reading: the
   `Dispatcher`'s config (re-read from client.toml), the tracker's
   connection, and nothing else held across an await that affects state
   outside the process. Job state, the `max_jobs` queue (tickets and slot
   locks) and notice markers are files; notices run in their own command.
   `extend_job` writes a request file before its wait. Found by the git
   test: a git command killed with the call (stdin closed, runtime
   dropped, `kill_on_drop`) during `git commit`'s pre-commit hook left
   `.git/index.lock`, which refuses every later git command. Test
   `a_git_commit_outlives_a_client_that_exits_mid_call`.

## Decisions (and why)

- `dispatch`: reuse the existing recovery, and make a retry wait for it.
  The intent record already existed (`state.json` before the claim), and
  moving the claim into the supervisor would move the refusals out of
  `dispatch`'s synchronous answer, which design.md "Job supervisors"
  decided to keep. The wait runs before the task lock is taken: the
  recovery process takes the task lock itself (recover_main step 3, up to
  60 s), and a dispatch holding it while waiting would block it. The first
  version waited while holding the lock and failed when the start-up
  recovery won the race.
- `pickup`: idempotent retry only. A start-time recovery would have to
  change the person's working tree without a request, and the claim
  standing without a checkout is already the behaviour when the checkout
  is skipped.
- `checkpoint`: an intent record plus an idempotent retry. A retry alone
  does not cover a session that never retries; a record alone does not
  stop a retry from recording a second handoff. The record is written
  after the commit, when the commit id is known, and before the push, so a
  push that lands after the client died is still covered; at start
  `ls-remote` tells whether the push landed. A `recorded` record is kept
  24 hours so a retry after a lost answer is recognised. The dedupe applies
  only when a record with the same body and commit exists and no
  `task_claimed` event followed it (the record keeps the last claim's
  event id). The first version had no claim condition and broke
  `tests/handoff.rs` `a_codex_session_id_in_the_request_metadata_is_recorded`
  and `a_codex_model_in_the_request_metadata_is_recorded`, which repeat
  pickup + checkpoint(release) rounds with the same body at the same
  commit: the second round's handoff was deduped into the first. With the
  condition, a new pickup starts a new round. A deliberate repeat of the
  same body at the same commit with no claim in between, within 24 hours,
  returns the first handoff and writes none, so it does not extend the
  lease as `write_handoff` would; I judged that acceptable, since nothing
  changed.
- Git outlives the call in the MCP process only. A supervisor's git must
  stay in its process group, because recovery kills a dead supervisor's
  group (`procs::kill_owner_group`, test hook `in_finishing_git`).
- `cancel_job`, `extend_job`: no change; they already write their request
  before waiting.

## Mutation checks

Each test was run with its recovery step removed (script outside the tree;
`cargo test -p autobahn-client --test interrupt -- --exact <test>`); every
one failed at the asserting line:

| Mutation | Test |
| --- | --- |
| `recover_main`'s `dispatching` arm releases nothing (`if false && claimed`) | `a_dispatch_killed_after_its_claim_is_released_by_the_next_client` (lease still held) |
| `settle_interrupted_dispatch` not called | `a_retried_dispatch_after_an_interrupted_one_makes_one_job` (dispatch refused) |
| server `claim_task` drops `OR lease_actor_id = ?1` | `a_retried_pickup_after_an_interrupted_one_checks_out` (pickup refused) |
| `checkpoints::resume` not called at start | `a_checkpoint_killed_after_its_push_is_recorded_by_the_next_client` (no handoff in 60 s) |
| the retry's `existing` check skipped, with and without the start-up resume | `a_retried_checkpoint_records_one_handoff` (two handoffs) |
| `already_recorded` not consulted | `a_retried_checkpoint_with_release_records_one_handoff` (refused) |
| `git::outlive_caller` not called | `a_git_commit_outlives_a_client_that_exits_mid_call` (commit never lands) |
| cancel file written after the pause point | `a_cancel_whose_client_is_killed_still_cancels` (job not canceled) |
| the record's claim condition dropped (the first version) | `tests/handoff.rs` codex session-id and model tests (second round's handoff deduped) |
| supervisor compares against no snapshot | `the_shared_state_report_does_not_need_the_dispatching_client` (no `config: changed`) |

## Ruled out

- Moving the shared-state snapshot into the job's state directory. It
  already lives in the detached supervisor, so the client's exit does not
  lose it; persisting it would only help a supervisor that dies, which
  is outside this task. Reopen if supervisor deaths become common.
- Removing a stale `index.lock` at the next call. Another git process may
  hold it; letting git finish avoids creating it instead.
- A start-time recovery for `pickup` (above).

## Left to do

- A record is completed only at client start; a long-running client does
  not pick up records another client left (AB-100 is the analogous gap for
  kept releases).
- A kill that walks the process tree from the client's pid would still
  kill a git command; I don't know whether Claude Code does that on a
  reconnect.
