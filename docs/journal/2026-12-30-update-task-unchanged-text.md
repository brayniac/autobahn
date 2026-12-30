---
status: shipped
opened: 2026-12-30
updated: 2026-12-30
task: AB-3909
branch: task/ab-3909
prs: []
---
# `update_task` records title, body and acceptance only when they change

## Goal

`update_task` (`crates/autobahn-server/src/service/tasks.rs`) put `title`,
`body` and `acceptance` in its `task_updated` event whenever the caller passed
them, even unchanged; `labels` and `workstream` were recorded only on a
change. Since AB-3841 (PR 301, entry
[2026-12-29-lease-loss-from-the-lease](2026-12-29-lease-loss-from-the-lease.md))
the client's job supervisor reads any of those three keys as a re-scope of the
task (`RESCOPE` in `crates/autobahn-client/src/lease.rs`), so a lost lease. A
caller that sent the same body again with a label edit on a running job's task
made the job report a lost lease and push to a side branch. The review of
AB-3841 found it and deferred it, since it errs on the safe side.

## What shipped

Each of the three keys, and its column in the `UPDATE`, is now set only when
the value differs from the task's current one: the title compared after
trimming (as stored, and as the held-actor `text_changed` check already
compared it), body and acceptance exactly. A changed value is recorded as
before (`title` the new text, `body` and `acceptance` `true`).

Test: `update_records_title_body_and_acceptance_only_when_changed` in
`crates/autobahn-server/tests/service.rs` (unchanged title, padded with
spaces, body and acceptance with a label change record only `labels`; then a
changed title, body and acceptance in turn each record only their own key).

Verification on 2026-12-30, on a host at load average about 210:
`.autobahn/pre-handoff` printed `pre-handoff: ok`.
`cargo test --locked --workspace --no-fail-fast` passed every target except
the client's `supervisor` (4 failed) and the researcher's `autobahn` (2) and
`write` (3). Each failure was a deadline, retry or elapsed-time assertion, and
reruns failed on different tests. The failed tests passed when rerun by name
with `--test-threads=1` (researcher) and `--test-threads=2` (supervisor). In
the first run the client's `dispatch` target passed its 190 tests but its
test-hygiene check found a leaked temp `credit` dir; it passed cleanly in the
second run.

## Readers of these keys

- `lease.rs` (`Who::allowed`, `RESCOPE`): a `task_updated` with none of
  `state`, `reproposed`, `title`, `body`, `acceptance` is allowed, so an
  unchanged resend with a label edit no longer reads as a loss. A real text
  change still does.
- `catch_up` (`crates/autobahn-server/src/service/attention.rs`) returns
  each event's `data` as stored and reads no key of it; an absent key is
  simply absent from the item.
- The web activity page (`web/src/pages/Activity.svelte`) and the project
  page (`Project.svelte`) print `data` as JSON text; an absent key is not
  shown.
- `OPEN_FLAG` (`crates/autobahn-server/src/service/mod.rs`) treats a
  research flag as edited by another actor when one of these keys (or
  `labels`) is in that actor's `task_updated`. An unchanged resend no longer
  counts as an edit, which matches its intent (the text did not change).
  `docs/design.md` had said "even to the same text"; that rule described
  what the event could tell, and is dropped on purpose.
- `record_attempt` (`crates/autobahn-server/src/service/training.rs`) takes
  every actor with one of these keys in a `task_updated` as an author of the
  task's text, for `training-export --exclude-model`. An actor that only
  resent the text is no longer one.
- The researcher's `answer` (`crates/researcher/src/post.rs`) reads only
  `declined` and `state` of `task_updated`.

## Ruled out

- Filtering the keys in `lease.rs` instead: the client cannot tell from the
  event whether the text changed (`body` and `acceptance` are recorded as
  `true`), and the event would still claim an edit that did not happen.
  Reopen if a reader needs to know a field was resent.

## Left to do

Nothing.
