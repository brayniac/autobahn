---
status: shipped
opened: 2026-12-15
updated: 2026-12-15
task: AB-566
branch: task/ab-566
prs: []
---

# Reading accept and decline of proposed flags as feedback

## Goal

Research flags are to arrive as proposed tasks, so a lead answers one by
accepting it (relevant) or declining it (not relevant). The research tool must
read that as feedback ("Research flags", "Research-tool changes", changes 2
to 4, in `docs/design.md`).

## What changed

- `answer` in `crates/researcher/src/post.rs` reads the newest `task_accepted`
  event, or `task_updated` event with `declined: true`, as the answer. An open
  proposed task is waiting. The reason is the newest `progress` note by the
  same actor at or before the event. A done or canceled task with neither event
  is read as before.
- `task_body` says to accept or decline after a one-sentence progress note.
  `ACCEPTANCE` changed with it, since the old text asked for a label and a
  move to done.
- Tests: unit tests next to the fixture tests in `post.rs`, and
  `accepts_and_declines_are_read_back` in `crates/researcher/tests/contract.rs`
  against the in-process server.

## Decisions

- No raise check (change 3). The design says it already works on proposed
  tasks and the skip on `done` or `canceled` tasks is optional.
- Backlog posting (change 4) is unchanged until the actor is held.

## Left to do

Deployment order, from the design: this reading goes to every instance before
a lead declines a flag there. The new body went out in the same build, so it
must not be deployed on an instance until that server's actor is held (AB-551);
until then a flag it files is not proposed and `accept_task` refuses it.
