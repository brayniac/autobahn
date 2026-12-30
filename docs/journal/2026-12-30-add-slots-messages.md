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
  pending request, says "the group takes no more slots" when the server's
  group is abandoning, abandoned or has a selection, as `add_group_jobs`
  (`crates/autobahn-server/src/service/groups.rs`) refuses every add to
  those. For a group that is open, or finished with no selection
  (`takes_more`), it says "another dispatch with the same arguments is a
  new add, which the server may refuse (for example while the task has a
  lease)". The first round said such a call "adds new slots once the task
  has no lease"; the T2 review of 60ef6d6 found it refused with `replaces`
  (the job's slot is already replaced) and for a finished group whose task
  has another live group, and by reading `add_group_jobs` also for a newer
  group, a done or canceled task and the slot limit.
- `add_slots` keeps the slot numbers of the group it fetches before the add.
  When it reused a pending request, the new `reuse_warning` compares them
  with the `slots` of the server's answer (the slots the request added): all
  there means an earlier call had added them and this one added none; any
  missing means they were added after this call began, by this call or by a
  concurrent one that sent the same request. With no fetched slots (the
  group was just created on the server) or no `slots` in the answer, it
  keeps the conditional wording. Every form ends with "another call with the
  same arguments is a new add, which the server may refuse". The warning is
  pushed after the server answers, where the answer's `slots` are known.
- The refusal of an add with other arguments says this client recorded no
  outcome of the pending request's next slot, and that a dispatch of the
  group or the resume pass may have run that slot since. The comment on
  `GroupFile::pending_add` says the same.
- `docs/design.md`, the group-file note on `add_group_jobs`, says which
  groups take no more slots and which adds the server may refuse; the
  CHANGELOG entry of AB-4059 points to this change.

Tests, in `crates/autobahn-client/tests/supervisor/groups.rs`:

- `slots_are_added_to_an_open_group`: a first add has no "repeated the
  pending" warning.
- `repeat_the_add` (used by the three repeat tests of AB-4059) checks the
  warning says "an earlier call had added its slots [2], so no new slots
  were added" and that another identical call "is a new add, which the
  server may refuse".
- `a_repeat_on_an_abandoned_group_promises_no_more_slots`: a kill past the
  add, `abandon_group`, then the repeat: the error says the slots were
  already added and the group takes no more slots, and not "adds new
  slots"; `pending_add` is gone; the next identical call is refused with
  "takes no more slots".
- `a_repeat_while_a_slot_runs_here_clears_the_request`: a kill past the
  add, `dispatch(task, group)` starts slot 1 (which leaves `pending_add`),
  then the repeat while that job runs: 3 slots, the no-new-slots warning,
  `pending_add` gone. This covers the "running here" clear.
- `a_repeat_with_no_planned_slot_clears_the_request`: a kill past the add,
  slot 1 runs, slot 2 is claimed with `claim_task` by a job id of no client
  here, so the group is open with no planned slot; the repeat's error says
  "has no planned slot", "were already added" and "is a new add", and
  `pending_add` is gone. This covers the "no planned slot" clear, and an
  open group read as closed.
- `a_repeat_on_a_finished_group_clears_the_request`: the error says "is a
  new add, which the server may refuse" and not "adds new slots".
- `a_repeat_on_a_selected_group_promises_no_more_slots`: a kill past the
  add, both added slots run, every attempt is reviewed and one selected; the
  repeat's error says "is finished" and "the group takes no more slots".
- `a_repeat_on_an_abandoning_group_promises_no_more_slots`: a kill past the
  add, `dispatch(task, group)` starts slot 1, `abandon_group` leaves the
  group abandoning; the repeat's error says "is abandoning" and "the group
  takes no more slots".
- `a_reused_request_the_server_never_saw_adds_its_slots`: `pending_add` is
  set with `groups::update` to a request with `replaces` that was never
  sent, and `add_slots` with those arguments sends it: the warning says "its
  slots [2] were added after this call began" and "is a new add", and not
  "had added"; once the slots ran, the next identical call is refused with
  "cannot be replaced".

Checked by mutation, one at a time: removing the "running here" clear in
`dispatch_next` fails `a_repeat_while_a_slot_runs_here_clears_the_request`;
removing the "no planned slot" clear fails
`a_repeat_with_no_planned_slot_clears_the_request`; pushing the reuse
warning on every add fails `slots_are_added_to_an_open_group`.
The second round's mutations, each run on its own: `reuse_warning` always
taking the "had added" branch fails
`a_reused_request_the_server_never_saw_adds_its_slots`; `takes_more`
ignoring the selection fails
`a_repeat_on_a_selected_group_promises_no_more_slots`; `takes_more` taking
an abandoning group as open fails
`a_repeat_on_an_abandoning_group_promises_no_more_slots`; `takes_more`
taking an open group as closed fails
`a_repeat_with_no_planned_slot_clears_the_request`. The three mutations of
the first round were run again and still fail their tests. With no
mutation, `cargo test --locked -p autobahn-client --test supervisor groups::`
passes 55 tests.

## Decisions

- Compare slot numbers, not request ids: the server's slot view
  (`fetch_group`) does not carry a slot's request, and the answer's `slots`
  with the slots fetched before the call is enough. A concurrent identical
  add from another client between the fetch and the add could make the
  warning say "this call added" for slots the other call added. The first
  round left that wording, reasoning that the group file's lock orders the
  two calls; the T2 review of 60ef6d6 reproduced it with two live clients on
  one state directory, as the lock covers the update of the file and not the
  span from the fetch to the add. The warning now says those slots "were
  added after this call began", which holds for either call, and its head
  says the request was "left by an earlier call with these arguments", not
  that the earlier call was interrupted.
- Promise nothing about the next add to a group that may take one: say it
  is a new add, which the server may refuse, and name the lease as an
  example. The client does not check all of `add_group_jobs`'s refusals
  before the call, and a list of them in the message would go stale with
  the server. Reopen if the client comes to check them first.

## Ruled out

- Leaving out the warning when the comparison shows this call added the
  slots: the lead may still have meant a repeat and needs to know the
  request id was reused. Reopen if leads find it noisy.

## Left to do

- The AB-4059 entry's open item stands: a `pending_add` cannot be cleared
  while its worker fails `check_group_worker` or `check_dispatch`.
