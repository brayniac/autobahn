---
status: shipped
opened: 2026-12-30
updated: 2026-12-30
task: AB-4397
branch: task/ab-4397
prs: []
---
# Add-slots messages for a closed group, and tests of the pending_add clears

## Goal

The review of AB-4059 (PR #322; see
[2026-12-29-repeated-add-slots.md](2026-12-29-repeated-add-slots.md)) found
that the messages of `add_slots` and `dispatch_next`
(`crates/autobahn-client/src/groups.rs`) said more than the client knew, and
that three of the cases were untested:

1. After a kill past the add and an abandon of the group, a repeat said the
   request was cleared "so another dispatch with the same arguments adds new
   slots". The next call was refused: "is abandoned; it takes no more slots".
   The same held, by reading, for an abandoning group and one with a
   selection. `docs/design.md` and the CHANGELOG entry of AB-4059 said it in
   general.
2. Of the clears of `pending_add` on a definite answer, removing the ones
   for "a slot is running here" and "no planned slot" passed every group
   test.
3. Showing the reuse warning on every add passed every test.
4. The reuse warning said "if it had already added its slots", without
   saying whether it had, and "another call with the same arguments adds new
   ones", which holds only once the task has no lease.
5. The refusal of an add with other arguments, and the comment on
   `GroupFile::pending_add`, said the pending request's next slot had no
   dispatch outcome yet; `dispatch(task, group)` or the resume pass may
   have run it.

## What shipped

- `dispatch_next`'s error for a group with no slot to dispatch, with a
  pending request, says "another dispatch with the same arguments adds new
  slots once the task has no lease" only when the server's group is open,
  or finished with no selection (`takes_more`). Otherwise it says "the group
  takes no more slots". These match the server's refusals in
  `add_group_jobs` (`crates/autobahn-server/src/service/groups.rs`): a
  selection, an abandoning or abandoned group, and a lease.
- `add_slots` keeps the slot numbers of the group it fetches before the add.
  When it reused a pending request, the new `reuse_warning` compares them
  with the `slots` of the server's answer (the slots the request added): all
  there means the earlier call had added them and this one added none; any
  missing means this call added them. With no fetched slots (the group was
  just created on the server) or no `slots` in the answer, it keeps the
  conditional wording. Every form ends with "another call with the same
  arguments adds new slots once the task has no lease". The warning is now
  pushed after the server answers, so a refused call does not carry it.
- The refusal of an add with other arguments says this client recorded no
  outcome of the pending request's next slot, and that a dispatch of the
  group or the resume pass may have run that slot since. The comment on
  `GroupFile::pending_add` says the same.
- `docs/design.md`, the group-file note on `add_group_jobs`, and the
  CHANGELOG entry of AB-4059 say which groups take more slots.

Tests, in `crates/autobahn-client/tests/supervisor/groups.rs`:

- `slots_are_added_to_an_open_group`: a first add has no "repeated the
  pending" warning.
- `repeat_the_add` (used by the three repeat tests of AB-4059) checks the
  warning says the earlier call "had added its slots [2], so no new slots
  were added".
- `a_repeat_on_an_abandoned_group_promises_no_more_slots`: a kill past the
  add, `abandon_group`, then the repeat: the error says the slots were
  already added and the group takes no more slots, and not "adds new
  slots"; `pending_add` is gone; the next identical call is refused with
  "takes no more slots"; 3 slots.
- `a_repeat_while_a_slot_runs_here_clears_the_request`: a kill past the
  add, `dispatch(task, group)` starts slot 1 (which leaves `pending_add`),
  then the repeat while that job runs: 3 slots, the no-new-slots warning,
  `pending_add` gone. This covers the "running here" clear.
- `a_repeat_with_no_planned_slot_clears_the_request`: a kill past the add,
  slot 1 runs, slot 2 is claimed with `claim_task` by a job id of no client
  here, so the group is open with no planned slot; the repeat's error says
  "has no planned slot" and "were already added", and `pending_add` is
  gone. This covers the "no planned slot" clear.

Checked by mutation, one at a time: removing the "running here" clear in
`dispatch_next` fails `a_repeat_while_a_slot_runs_here_clears_the_request`;
removing the "no planned slot" clear fails
`a_repeat_with_no_planned_slot_clears_the_request`; pushing the reuse
warning on every add fails `slots_are_added_to_an_open_group`. With no
mutation, `cargo test --locked -p autobahn-client --test supervisor groups::`
passes 52 tests.

## Decisions

- Compare slot numbers, not request ids: the server's slot view
  (`fetch_group`) does not carry a slot's request, and the answer's `slots`
  with the slots fetched before the call is enough. A concurrent identical
  add from another client between the fetch and the add could make the
  warning say "this call added" for slots the other call added; both send
  the same request id only if they share the group file, whose lock orders
  them, so this was left.
- Say "once the task has no lease" rather than describing which job holds
  it: after a successful add the next slot's job usually holds the lease,
  and the server refuses an add under any lease.

## Ruled out

- Leaving out the warning when the comparison shows this call added the
  slots: the lead may still have meant a repeat and needs to know the
  request id was reused. Reopen if leads find it noisy.

## Left to do

- The AB-4059 entry's open item stands: a `pending_add` cannot be cleared
  while its worker fails `check_group_worker` or `check_dispatch`.
