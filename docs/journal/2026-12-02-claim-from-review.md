---
status: shipped
opened: 2026-12-02
updated: 2026-12-02
task: AB-50
branch: task/ab-50
prs: [13]
---
# Claiming a task in review moves it to in_progress

Status: shipped.

## Goal

`claim_task` (and autobahn-client's `pickup`, which calls it) on a task in
`review` took the lease but left the state `review`, so a task a reviewer was
checking read as waiting for a reviewer in list views (AB-50).

## What landed

- `claim_task` moves `backlog`, `ready` and `review` to `in_progress` and
  stores the state it came from in the new column `tasks.in_progress_from`
  (`crates/autobahn-server/migrations/0009_in_progress_from.sql`,
  `claim_task` in `crates/autobahn-server/src/service/tasks.rs`). A claim on
  `blocked` or `in_progress` leaves state and column alone.
- `sweep_expired_leases` returns an expired `in_progress` task to `review`,
  keeping its assignee, when `in_progress_from = 'review'`; otherwise to
  `ready`, unassigned, as before. A NULL column (rows claimed before the
  migration) takes the `ready` path. The `lease_expired` event records `to`,
  the state after the sweep, next to `state`, the state before it.
- `attention` (AB-44) lists a swept lease as `lease_expired` only when the
  sweep sent the task to `ready` (`to`, or no `to` in older events). Without
  this, a review claim swept back to `review` and later moved to `ready` by
  `update_task` was listed as a lease that expired while in progress.
  Test: `an_expired_review_claim_is_listed_once_and_not_after_moving_to_ready`
  (`crates/autobahn-server/tests/attention.rs`).
- `docs/review-panel.md` (the AB-43 design) no longer says a claim leaves a
  task in `review`.
- `release_task` and `complete_task` are unchanged: release defaults to
  `ready` and accepts `review`; complete goes to `done` or `review`.
- `docs/design.md` "Task leases" gains a transition table. The `claim_task`
  tool description and the server instructions in
  `crates/autobahn-server/src/mcp.rs` say a review claim expires back to
  review. The places that said a lost dispatch job's task returns to
  `ready` (`docs/design.md`, the delegate skill, the `dispatch.rs` module
  comment) now say it returns to `review` when dispatched from `review`.
- The simulator model (`crates/autobahn-server/tests/sim/engine.rs`) tracks
  `in_progress_from` and allows `review -> in_progress` on claim and
  `in_progress -> review` on sweep.

## Decisions

- Move to `in_progress` rather than keep `review` and show the lease holder.
  `search_tasks` orders by state and `project_brief` counts tasks by state
  (`crates/autobahn-server/src/service/projects.rs`), so a state that matches
  the work fixes every view at once without each view checking the lease.
- Lease expiry after a review claim returns to `review`, not `ready`. The
  worker's attempt is still unreviewed; `ready` would invite a fresh dispatch
  over a commit nobody has judged. Releasing with findings still goes to
  `ready`, which is what the delegate skill's review flow does.
- A column, not the `task_claimed` event's `from_state`. A second claim of an
  expired, unswept lease (by the holder or someone else) records
  `from_state: in_progress`, so the latest event alone loses the original
  state. The column is set only when a claim moves the task into
  `in_progress`, which is the only way in (`update_task` refuses
  `in_progress`), so it is current whenever the state is `in_progress`.

## Ruled out

- Showing the lease holder as working while the state stays `review`. Every
  list and the attention view (AB-44) would need a lease check. Reopen if a
  consumer needs to tell "being reviewed" apart from "being worked on" and
  the history's `from_state` is not enough.

## Verification

`cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D
warnings` and `cargo test --workspace --all-targets` pass on the branch. The
migration was written as 0007 and renumbered to 0009 when AB-44 (0007) and
AB-66 (0008) merged first. New tests in
`crates/autobahn-server/tests/service.rs`:
`claim_from_review_moves_to_in_progress`,
`release_after_claim_from_review`, `complete_after_claim_from_review`,
`lease_expiry_after_claim_from_review_returns_it_to_review`.

## Left to do

- Nothing for this effort.
