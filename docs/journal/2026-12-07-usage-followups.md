---
status: shipped
opened: 2026-12-07
updated: 2026-12-07
task: AB-38
branch: task/ab-38
prs: []
---
# Usage and /metrics follow-ups

## Goal

Three gaps left by AB-33 (#33): a trajectory over 16 MiB was dropped by the
client, so its attempt had NULL usage; `metrics::render` ran its queries
outside one transaction; and `usage::pi` parsed on an async worker thread.

## What shipped

- `crates/autobahn-types/src/usage.rs` (moved from the server): `Usage`,
  `extract` and the bounds, plus `Usage::bounded`. `CLAUDE_STREAM` and
  `PI_SESSION` moved to `crates/autobahn-types/src/lib.rs`; the server
  re-exports them.
- `NewAttempt.usage`: set by `attach_trajectory` in
  `crates/autobahn-client/src/dispatch.rs` when the trajectory is left out
  (over 16 MiB, or over the request body limit). `usage_of_files` reads the
  files a line at a time (`feed_lines`) into
  `autobahn_types::usage::LineExtractor`. A line over `MAX_USAGE_LINE`
  (16 MiB) is skipped without being held, so memory use is bounded by that;
  there is no cap on total size. Test `an_over_long_usage_line_is_skipped`.
- `record_attempt` in `crates/autobahn-server/src/service/training.rs`
  extracts from a sent trajectory in `spawn_blocking`; only a request with no
  trajectory has its `usage` stored, through `Usage::bounded`.
- `metrics::render` runs all queries in one read transaction.
- Tests: `client_usage_is_stored_only_without_a_trajectory`,
  `an_over_cap_trajectory_is_replaced_by_its_usage`,
  `a_trajectory_that_escapes_past_the_body_limit_is_replaced_by_its_usage`
  (mutation-checked: `let _ =` in place of the assignment fails it),
  `line_feeding_matches_extract`, `bounded_drops_out_of_range_fields`.

## Decisions

- Client usage is ignored when a trajectory is present, so a client cannot
  override what the server reads itself.
- The trajectory is cloned into the blocking task (the handler borrows the
  request); the copy is a memcpy of at most 48 MiB.

## Verification

- `cargo fmt --all -- --check`: clean.
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: clean.
- `cargo test --workspace --all-targets --locked`: every suite passed, no failures.
- Mutation: replacing `attempt.usage = ...` with `let _ = ...` in the body-limit
  branch of `attach_trajectory` fails
  `a_trajectory_that_escapes_past_the_body_limit_is_replaced_by_its_usage`.

## Left to do

Clients older than this change send no `usage`, so their over-cap attempts
stay NULL. Reopen if per-model totals still read low.
