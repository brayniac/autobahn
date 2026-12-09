---
status: shipped
opened: 2026-12-09
updated: 2026-12-09
task: AB-155
branch: task/ab-155
prs: []
---
# Per-actor intake gate: held actors' tasks wait for acceptance

## Goal

Agents the owner did not start (a research project's paper finder, the
maintainer's triage worker) will create tasks. The owner decided on
2026-12-09 on a per-actor setting: a trusted actor creates tasks as before; a
held actor's tasks wait until a trusted actor accepts them, so no lead
session or dispatched worker picks one up first. Triage is through MCP.

## What changed

- Migration `crates/autobahn-server/migrations/0014_intake_gate.sql` adds
  `actors.intake` (`trusted` or `held`, default `trusted`, with a CHECK)
  and `tasks.proposed` (integer, default 0). Every existing actor comes out
  `trusted`; `existing_actors_are_trusted_after_the_migration` in
  `crates/autobahn-server/tests/intake.rs` runs migrations 1-13, inserts
  actors, then opens the service and reads them back.
- `Service::create_task` (`src/service/tasks.rs`) sets `proposed` and puts
  the task in `backlog` when the caller is held; the `task_created` event
  carries `proposed: true` and `requested_state`.
- `claim_task`, `release_task` and `complete_task` refuse a proposed task
  with a conflict naming the creator and `accept_task`. `update_task` on a
  proposed task refuses any state change by a held actor (forbidden) and
  any state other than `canceled` by a trusted one (invalid); a trusted
  `canceled` is a decline, recorded as `task_updated` with `declined: true`.
- New `Service::accept_task` and MCP tool `accept_task` (task, state
  `backlog` default or `ready`, optional priority). Trusted only. Records
  `task_accepted` with `proposed_by` and state and priority before and
  after. `task_accepted` is in `catch_up`'s kinds.
- `attention` kind `proposed` (last in `ATTENTION_KINDS`): open proposed
  tasks, `since` = creation, `why` names the creator.
- `Task.proposed`, `TaskAck.proposed`, `TaskBrief.proposed`, and
  `Actor.intake` (so `whoami` shows it).
- Admin CLI (`src/main.rs`): `token-create --held` creates the actor held;
  `actor-intake HANDLE [--agent NAME] trusted|held` changes one.
- autobahn-client needed no code change: `dispatch` and `pickup` claim with
  `claim_task` and return its error. `a_proposed_task_is_not_dispatched`
  (`crates/autobahn-client/tests/dispatch.rs`) and
  `pickup_of_a_proposed_task_returns_the_servers_refusal`
  (`crates/autobahn-client/tests/handoff.rs`) check the message reaches the
  caller and no job or lease is left.

## Decisions

- A declined task keeps `proposed = 1`. If the decline cleared it, a held
  actor could reopen its own declined task with `update_task` (held actors
  may change state of tasks that are not proposed) and bypass the gate.
  `accept_task` works on a declined task and reopens it.
- `release_task` and `complete_task` are refused as well as `claim_task`.
  The task only names `claim_task`, but `complete_task` needs no lease, so
  without the check a held actor could move its own proposed task to
  `done`.
- `token-create --held` on an actor that exists as `trusted` is refused
  rather than ignored or applied, so an operator does not believe an
  existing actor was made held when it was not; `actor-intake` is the one
  way to change an existing actor.
- `actor-intake` does not touch tasks already proposed: making an actor
  trusted is not an acceptance of its earlier tasks.
- A held actor's `update_task` of a task that is not proposed is unchanged.
  The task scoped the restriction to proposed tasks.

## Ruled out

- A label instead of a column: the creator could remove it with
  `update_task` (the task body says so). Reopen if labels gain per-actor
  write rules.
- Per-project intake: out of scope per the task; reopen if one actor must
  be trusted in one project and held in another.

## Verification

- `cargo test -p autobahn-server --test intake`: 6 tests pass.
- Mutation: removing the `before.proposed` check in `claim_task` made
  `a_held_actors_task_is_proposed_in_backlog_and_cannot_be_claimed` and
  `attention_lists_proposed_tasks_oldest_first_until_accepted_or_declined`
  fail; restored.
- `cargo test --workspace` at 85c1244: every test binary passed (exit 0).
  The client tests and the CLI test added after it,
  `a_proposed_task_is_not_dispatched`,
  `pickup_of_a_proposed_task_returns_the_servers_refusal` and
  `token_create_held_and_actor_intake_through_the_binary`, pass on their own.
- `cargo clippy --all-targets -- -D warnings` and `cargo fmt --all --check`
  clean at f8fe0b7.

## Left to do

- The web UI inbox for proposed tasks (AB-6).
- Notifications when a task is proposed: out of scope.
