---
status: shipped
opened: 2027-01-01
updated: 2027-01-01
task: AB-4462
branch: task/ab-4462
prs: []
---
# `ready_dispatch` dates from the end of an abandoned group too

## Goal

AB-4157 made `ready_aged` date a task from the later of its last update and
its newest attempt group's end, because abandoning a group before any slot
was claimed does not update the task (follow-up section of
[2026-12-29-ready-aged-demand](2026-12-29-ready-aged-demand.md)).
`ready_dispatch` kept the old rule: `since` was the later of the lead handoff
doc version and the task's `updated_at`
(`crates/autobahn-server/src/service/lead_demand.rs`, before this change). The
client filters a `ready_dispatch` for a task the ended lead was launched for
against that lead's clean end (`crates/autobahn-client/src/leads/decide.rs`),
so a task named in "Next dispatches" whose group was abandoned after the
lead's clean end kept a `since` from before it and was filtered out; without
`ready_aged` on, no lead started for it. The review of AB-4157 (PR #326)
found this by reading.

## Done

- Confirmed with a test first:
  `ready_dispatch_dates_from_the_end_of_an_abandoned_group` in
  `crates/autobahn-server/tests/lead_demand.rs` names a task in a handoff
  doc, makes a group and abandons it 30 minutes later, and expects `since`
  at the abandon; the old query returns the doc's time, T0 (see "How it was
  verified").
- `ready_dispatch`'s `since` is now the latest of the doc version, the
  task's `updated_at` and the largest `updated_at` of its attempt groups.
  The query that already checked for a running group returns that maximum
  too, so there is no extra query. Every group of a task that passes the
  check has ended, so its largest `updated_at` is the newest end, as in
  `ready_aged`.
- The `lead_demand` tool text (`crates/autobahn-server/src/mcp.rs`), the
  module docs, `docs/design.md` (the reasons table and the `ready_dispatch`
  note) say so.
- `lead-resume/references/unattended.md` ("Ready-aged tasks") says a task a
  lead left `ready` is demand again once it is updated or an attempt group
  of it ends; autobahn-skills 0.4.35 in both `plugin.json` files.
- `unattended.md` ("When to stop") and `lead-suspend/SKILL.md` (section 6)
  say that the client also exits a session whose lease expired, if nobody
  has held the lease since and the handoff was written after the expiry.
  The client does so since AB-4334; the skills named the release only.
- `docs/design.md`'s `ready_aged` note rewrapped at 80 (one line was 104).

## Decisions

- The AB-3694 CHANGELOG entry was not changed: it is under 0.1.37, already
  released, not under Unreleased (`CHANGELOG.md`), and the task asked for the
  edit only if it was still unreleased. The new Unreleased entry states the
  rule for both kinds.
- `demand_since` (`crates/autobahn-server/src/service/stuck.rs`) still dates
  a `ready_dispatch` from the task's `updated_at`. Nothing is filed earlier
  for it: the scan also waits until `lead_demand`'s own `oldest_since`, which
  counts the group's end, is past the threshold. Kept, so that abandoning a
  group does not push again for demand the owner was already told of. This is
  from reading the code, not from a test. Reopen if such a task waits
  unnoticed.

## Ruled out

- Updating the task's `updated_at` when a group is abandoned: it would also
  move `review`'s `since` and `catch_up`'s view of the task, and AB-4157
  chose to read the group's end instead. Reopen if a third reason needs the
  same date, so a column for it would pay.

## Left to do

Nothing.

## How it was verified

- With `lead_demand.rs` as on main (fb50d53e) and the new test,
  `cargo test --locked -p autobahn-server --test lead_demand
  ready_dispatch_dates` fails at the first assertion after the abandon:
  `left: [("WEB-1", 1798156800000)]` (T0, the doc), `right: [("WEB-1",
  1798158600000)]` (T0 + 30 min, the abandon).
- With the fix: `cargo test --locked -p autobahn-server --test lead_demand`
  20 passed; `--test stuck` 64 passed; `cargo test --locked -p
  autobahn-client --test skill` 13 passed.
