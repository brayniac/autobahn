---
status: shipped
opened: 2026-12-29
updated: 2026-12-29
task: AB-4059
branch: task/ab-4059
prs: []
---
# A repeated add-slots call after an interruption adds each slot once

## Goal

The review of AB-3982 (see
[2026-12-28-lead-dispatch-subscription-scope.md](2026-12-28-lead-dispatch-subscription-scope.md),
"Review follow-up (AB-3982)") found that `add_slots`
(`crates/autobahn-client/src/groups.rs`) removed `pending_add` from the
group file right after `add_group_jobs` answered, before `dispatch_next`.
A client killed there, or a `dispatch_next` that failed before
`start_slot` (a failed `fetch`), left no request id, so a repeat of the same
`dispatch(task, group, workers)` sent a new one and the server added the
slots again: the reviewer's probe ended with 4 slots instead of 3. The
error of a failed `fetch` also did not say how to go on.

## What shipped

- `add_slots` no longer clears `pending_add` after the server's answer. It
  passes the request to `dispatch_next`, which clears it once the slot's
  dispatch has an outcome: after `start_slot` returns (a job, or an error
  that already names `dispatch(task, group)`), or when the server's group
  is not open, has no planned slot, or has a slot claimed and running
  here. A refusal of `add_group_jobs` still clears it at once, as before.
- An error before that outcome (settling an interrupted dispatch, the
  `fetch`, or a server that does not know the group) keeps `pending_add`
  and gets the context "the slots of request ... were added to group ...,
  but its next slot was not dispatched; repeat the dispatch with the same
  arguments, which adds no slot twice".
- A repeat works because the server's `add_group_jobs` is idempotent on
  `request` and answers a known request with the slots it added, before
  any other check (`crates/autobahn-server/src/service/groups.rs`,
  `add_group_jobs`).
- `docs/design.md`, the `dispatch(task, group, workers, replaces?)` note,
  says when `pending_add` is cleared.
- Review follow-up (a7d385b). The client cannot tell a repeat from a
  deliberate call with the same arguments, so it says what it did:
  - A call that reuses a pending request adds a warning to the group view:
    it repeated the request, added no new slots if the request had added
    them, and another identical call adds new ones. Without it, a lead
    who ran the added slot with `dispatch(task, group)` after a kill (which
    leaves `pending_add`) and then deliberately added the same workers got
    a success that added nothing.
  - With a pending request, the "group ... is {state}" and "has no planned
    slot" errors of `dispatch_next` say the request's slots were already
    added and the request is cleared, so another identical call adds new
    slots. Without it, two such calls after the added slots all ran looked
    like one refusal and then a silent add.
  - `docs/design.md`, the group-file note on `add_group_jobs`, and the
    comments on `PendingAdd`, `GroupFile::pending_add` and `add_slots` no
    longer say the request is removed when a response arrives. The refusal
    of an add with other arguments says the earlier request is pending,
    not that it "got no response", which was no longer always true.

Tests, in `crates/autobahn-client/tests/supervisor/groups.rs`:

- `a_repeat_after_a_kill_past_the_add_adds_each_slot_once`: a client
  paused at `group_after_add_slots` is killed; `pending_add` is still set;
  the repeated `dispatch` leaves 3 slots, clears `pending_add` and starts
  slot 1.
- `a_failed_fetch_after_the_add_names_the_next_step`: the same pause, the
  server's proxy stopped, the pause released; the error names the repeat
  with the same arguments; with the proxy back, the repeat leaves 3 slots.
- `a_repeat_after_a_kill_before_start_slot_adds_each_slot_once`: a kill at
  `group_before_start_slot`, then the repeat, leaves 3 slots. Clearing
  `pending_add` right after the `fetch` fails it.
- `an_add_that_reuses_a_pending_request_says_it_added_no_slot`: a kill past
  the add, `dispatch(task, group)` runs slot 1, then the same add leaves 3
  slots, clears `pending_add` and warns that no new slots were added.
- `a_repeat_on_a_finished_group_clears_the_request`: a kill past the add,
  slots 1 and 2 run, then the repeat is refused with the "already added"
  wording, `pending_add` is gone, and an add of two workers gives 5 slots.
  Removing the three clears on the definite answers fails it.
- `repeat_the_add`, the helper of the three repeat tests above, also checks
  the reuse warning.

## Decisions

- Keep `pending_add` rather than only naming `dispatch(task, group)` in
  every later error. The task offered both; keeping it also makes a repeat
  after a kill safe, which no error message can, and it matches the
  existing promise in `docs/design.md` that a repeat with the same
  arguments adds no slot twice.
- Clear after `start_slot` returns, not right after the `fetch`. A kill
  between the two (`group_before_start_slot`) would otherwise still double
  the slots. A kill inside `start_slot` is safe to repeat as well: the
  repeat's `dispatch_next` settles the interrupted dispatch first, or finds
  the slot running here.
- Clear on the definite answers (group not open, no planned slot, slot
  already running here). Kept, they would make a repeat give the same
  answer forever and refuse an add with other arguments.

## Ruled out

- Clearing `pending_add` in the error path of `dispatch_next` as well: the
  error before the outcome is exactly the case a repeat must cover. Reopen
  if a stale `pending_add` is seen refusing a later add with other
  arguments; the refusal names the request to repeat.

## Left to do

- Not fixed: a `pending_add` cannot be cleared while its worker fails
  `check_group_worker` (or `check_dispatch`) in `add_slots`, because those
  checks run before the marker is looked at. If the worker's config was
  removed or changed after a kill past the add, every add with other
  arguments is refused until the config is restored and the pending call
  is repeated. Reopen if a lead hits it; a fix would let a repeat whose
  worker no longer passes clear a marker whose slots the server has.
