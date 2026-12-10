---
status: shipped
opened: 2026-12-07
updated: 2026-12-07
task: AB-146
branch: task/ab-146
prs: []
---
# Token accounting: per-turn usage, review usage, rollups

## Goal

Know where tokens go: by role (worker, reviewer, lead), by worker and model,
per task, and inside an attempt. Before this, `attempts` had per-attempt
totals (AB-33, [2026-11-30-usage-and-metrics.md](2026-11-30-usage-and-metrics.md))
and nothing finer; reviews and lead sessions were not counted.

## Findings from captures

All from trajectories under `~/.local/state/autobahn/jobs/*/trajectory/` on
the dispatching machine, read with throwaway Python on 2026-12-07.

- Claude Code writes one `assistant` event per content block. The events of
  one response share `message.id` and carry the same `usage`. Job 6b1716e8
  (AB-100): 107 events, 60 distinct ids. Summed by id, input, cache-read and
  cache-write equal the `result` line exactly (122, 6,448,781, 137,682).
- In stream-json, an event's `output_tokens` is the count at the start of
  streaming: 1,576 summed against 34,903 in the `result` line. In a session or
  subagent transcript (`projects/.../*.jsonl`) the same field is the final
  count.
- Subagent inclusion (the open question from AB-33). Job 6b16eb17 (AB-107)
  started one subagent and wrote two `result` lines, both at the end of the
  file; it is the fixture
  `crates/autobahn-types/tests/fixtures/claude-subagent-multi-result.jsonl`.
  Each line's `usage` covers its segment's main thread only: 2,576,299 +
  427,296 = 3,003,595 cache-read tokens, equal to the main-thread assistant
  events. `modelUsage` is the same on both lines and is cumulative with the
  subagent: 4,777,311 cache-read = 3,003,595 main + 1,773,716 from events with
  `parent_tool_use_id` set; cache-write 183,068 = 99,288 + 83,780.
  `total_cost_usd` and `duration_api_ms` are also cumulative. So
  `result.usage` covers the main thread of its segment, and `modelUsage` and
  `total_cost_usd` are cumulative and include subagents. The test
  `claude_subagents_and_result_segments_are_all_counted` in
  `crates/autobahn-types/tests/turns.rs` asserts these figures.
- `modelUsage` can exceed the sum over `assistant` events: it also counts
  model calls that write no `assistant` event, such as Haiku calls. Measured
  on 2026-12-07 (not in the tree): the last line's `modelUsage` cache-read
  differs from the summed turns in 54 of 684 Claude trajectories on the
  dispatching machine. So turn sums equal the attempt's columns in most runs,
  not all.
- Measured on 2026-12-07 (not in the tree): 199 of 684 Claude trajectories on
  the dispatching machine have more than one `result` line. Before this
  change the extractor read the last line's `usage` only, so those attempts
  stored the last segment's main-thread tokens next to the whole run's cost,
  and every run with a subagent stored only its main thread's tokens, even
  with one result line.
- Relative list prices, fitted by least squares to `modelUsage` of 414 Opus
  5.5 and 261 Sonnet 5.5 result lines: input 1, output 5, cache read 0.05,
  five-minute cache write 1.25, one-hour cache write 2, at $4 (Opus 5.5) and
  $2 (Sonnet 5.5) per million input tokens. The fit is exact to the printed
  digits. Haiku 5.5 (17 lines) was singular and is left out.
- Claude Code 2.1.337 writes a subagent's transcript to
  `<profile>/projects/<project dir>/<session id>/subagents/agent-<agent id>.jsonl`
  and `agent-<agent id>.meta.json` (`description`, `model`, `toolUseId`,
  `agentType`). Seen in three lead sessions of this repository.

## What changed

- `crates/autobahn-types/src/usage.rs`: Claude totals sum `num_turns` and
  `usage` over result lines and take tokens from the last line's
  `modelUsage` when present; API time and cost from the last line.
- `crates/autobahn-types/src/turns.rs`: `TurnExtractor`, `breakdown`,
  `summarize`, `claude_cost_split`, `transcript_usage`. A turn is a distinct
  Claude `message.id` or a pi assistant message. Context growth is the next
  turn's `input + cache_read + cache_write` in the same thread minus this
  turn's; subagent turns are their own threads.
- Migration 0012: `attempt_turns (attempt_id, breakdown JSON)` and usage
  columns on `reviews`.
- `crates/autobahn-server/src/service/training.rs`: ingest stores the
  breakdown; `review_attempt` stores bounded `usage`; `backfill_usage`
  recomputes usage and the breakdown for attempts with a stored trajectory
  and no breakdown.
- `crates/autobahn-server/src/service/accounting.rs`: `attempt_usage`,
  `task_usage`, `project_usage`, exposed as MCP tools and
  `GET /api/{attempts/{id},tasks/{ref},projects/{key}}/usage`.
- `crates/autobahn-server/src/metrics.rs`: review usage series.
- `crates/autobahn-client/src/review_usage.rs` and the `subagent_usage` tool;
  the delegate skill passes its result to `review_attempt`.

## Decisions

- Storage: option (a), a table filled at ingest, holding the breakdown as
  one JSON row per attempt. Option (b), computing on request, works only for
  attempts with a stored trajectory, and trajectories are stored only for
  opted-in projects; the breakdown holds no content, so it can be kept for
  all. Measured on the four largest Claude trajectories under the 16 MiB cap
  and two pi sessions (release build): 9.7-114 KB of JSON for 49-562 turns,
  about 200 bytes per turn and 1.5% of the trajectory, parsed in 5-23 ms. One
  JSON row rather than one row per turn, because every read so far wants a
  whole attempt; reopen if a cross-attempt query by tool name is needed often
  (`json_each` over the rows works meanwhile).
- Review usage is filled client-side from the subagent transcript, not by
  running reviews as dispatched jobs. A reviewer job would get usage as an
  attempt does, but needs dispatch to support a review role; left as a
  possible follow-up.
- The cost split scales fitted price ratios to the reported cost, so it
  needs no per-model price table. It applies one set of ratios to every
  model's tokens and estimates the one-hour cache-write share from the turns,
  so it is an approximation for a run that mixes models (doc comment of
  `claude_cost_split` in `crates/autobahn-types/src/turns.rs`). `subagent_usage` does need absolute prices
  (transcripts carry no cost) and knows only the two fitted models; for any
  other model it leaves `cost_usd` out.
- Context added per tool call shares a turn's growth by result bytes. Growth
  also includes the turn's own output tokens; for the turns that matter
  (large results) that part is small.

## Ruled out

- Summing per-turn `output_tokens` from stream-json as the attempt's output:
  it is the streaming-start count (above). Reopen if Claude Code's
  stream-json starts writing the final count on `assistant` events (check one
  capture's summed events against its `result` line).
- Treating `result.usage` as the run's total: it is one segment's main
  thread (above). Reopen if a Claude Code release changes `result.usage` to
  cover subagents or the whole run (check against a capture with a subagent
  and two result lines, as above).
- Running reviews as dispatched reviewer jobs so they become attempts: needs
  a review role in dispatch. Reopen when dispatch gains one.
- Using the per-model `modelUsage` entries and
  `cacheCreationEphemeral1hInputTokens` for the cost split: the split gives a
  rough picture of where cost goes, and a single-model run is the common
  case. Reopen if mixed-model runs (Opus with Haiku or Sonnet subagents)
  become a large share of cost.

## Review findings

Round 1 (attempt 01a25292, on ed00108), answered in the commits after it:

- A fixture and the figures quoted from it came from a trajectory of a
  project outside this repository. Replaced by the AB-107 capture above;
  every fixture's doc comment in `crates/autobahn-types/tests/turns.rs` names
  its AB job or session.
- design.md and the `turns` module docs said turn sums equal the attempt's
  columns exactly. Corrected to "in most runs", with the reason (above).
- The CHANGELOG entry left out runs with a subagent and a single result
  line. Added.

## Limits

- An attempt sent without its trajectory (over 16 MiB; see
  [2026-12-07-usage-followups.md](2026-12-07-usage-followups.md), still how
  `attach_trajectory` in `crates/autobahn-client/src/dispatch.rs` works) has
  usage but no breakdown.
- Attempts recorded before this change whose trajectory was not stored keep
  their old usage, including the last-segment undercount.

## Left to do

- Lead usage: deferred. Not built. A lead session's transcript has
  per-message usage and `transcript_usage` already sums it, so the reading
  side exists. What is missing is where to record it and how to attribute it:
  a lead session spans many tasks, and attributing by the window between a
  task's dispatch and its merge double-counts overlapping tasks. Follow-up
  task text for the lead to file: "Record lead-session usage per period (at
  `lead-suspend`, or a client call) as a project-level row with a time
  window, and report it unattributed in `project_usage`; attribute to a task
  only when the window holds one task."
  Done in AB-151: [2026-12-10-lead-usage.md](2026-12-10-lead-usage.md).
- After deploy, run `sudo autobahn-admin training-backfill-usage` once on the
  server VM. It recomputes usage and fills the breakdown for attempts with a
  stored trajectory and no breakdown; attempts without a stored trajectory
  keep their old usage.
- Open: reviews as dispatched reviewer jobs (see Ruled out) would give review
  usage without the client reading transcripts.
- Open: `subagent_usage` knows prices for Opus 5.5 and Sonnet 5.5 only;
  Haiku 5.5 had too few result lines to fit (above).

## Verification

On the dispatching machine (load average 115-165 during the runs):

- `cargo fmt --all -- --check`: clean.
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: clean.
- `cargo test --workspace --all-targets --locked`: the first run failed one
  test, `client_start_resumes_wait_for_a_lock_a_forked_child_holds`
  (`crates/autobahn-client/tests/supervisor.rs:3220`, "the child does not
  hold the lock"). That test came from AB-96, and this change does not
  touch `procs` or the supervisor. Rerun with `--no-fail-fast`: every
  binary passed (29 `test result: ok`, exit 0). The test then passed 3 of 3
  runs on its own.
- Mutation checks, each reverted afterwards:
  - Tool-result bytes not attached: both large-tool-result fixture tests
    fail.
  - No merge of events by message id: three fixture tests fail.
  - `modelUsage` ignored: the subagent and multi-result test fails.
  - Growth split evenly instead of by bytes: the Claude top-adder test
    fails.
  - Review usage not stored: three tests in
    `crates/autobahn-server/tests/accounting.rs` fail.
  - `rounds` off by one: the rollup test fails.
  - Review usage left out of the totals: two accounting tests fail.

Round 2, after replacing the subagent fixture (2026-12-07, same machine):

- `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets
  --locked -- -D warnings`: clean.
- `cargo test -p autobahn-types`, `cargo test -p autobahn-server --test
  accounting --test training --test metrics_http` and `cargo test -p
  autobahn-client --lib review_usage`: pass.
- Mutations against the new fixture, each reverted: `modelUsage` ignored
  makes `claude_subagents_and_result_segments_are_all_counted` fail (cache
  read 3,003,595 against 4,777,311); no merge of events by message id makes
  three of the four fixture tests in `crates/autobahn-types/tests/turns.rs`
  fail.
