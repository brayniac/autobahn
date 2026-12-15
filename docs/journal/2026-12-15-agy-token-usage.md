---
status: shipped
opened: 2026-12-15
updated: 2026-12-15
task: AB-592
branch: task/ab-592
prs: []
---
# Record token usage for agy (Antigravity) workers and backfill past attempts

## Goal

Antigravity (`agy`) workers ran with `--output-format stream-json` without a
recognised `trajectory_format`, so `attempt_usage` returned `usage: null` and
their runs were missing from project usage, daily usage and the model
scorecard. Record token and turn counts for `agy` workers without sending any
transcript text to the server, keep uncosted and partially costed work distinct
from `$0.00` across accounting, API and the web UI, document the worker
settings, and give the lead a safe backfill command (including `--print-jsonl`)
for past attempts.

## What landed

- `crates/autobahn-types/src/lib.rs`, `crates/autobahn-types/src/usage.rs`:
  added `ANTIGRAVITY_STREAM` (`"antigravity-stream-json"`) to `usage::extract`
  and `usage::LineExtractor`. Reads `input_tokens`, `output_tokens` and
  `cache_read_tokens` from the final `result` event's `result.usage` (falling
  back to the sum of `step_update.usage` if killed before `result`, never
  counting both), counts `step_update` events carrying usage as `turns`
  (`result.num_turns` is 1 for a whole run), skips non-JSON lines, and leaves
  `cache_write_tokens`, `api_ms` and `cost_usd` unset (`None`). Five unit tests
  on invented agy logs cover a finished run, a quota error `result`, a run
  killed before `result`, non-JSON lines, and capping/invalid values.
- `crates/autobahn-types/src/turns.rs`: documented why
  `antigravity-stream-json` is omitted from the per-turn breakdown (no
  transcript reaches the server, and there is no recorded list price for these
  models).
- `crates/autobahn-client/src/config.rs`, `src/dispatch.rs`,
  `src/supervisor.rs`, `src/gc.rs`, `tests/dispatch.rs`:
  - `WorkerConfig::check` refuses `trajectory_format =
    "antigravity-stream-json"` without `trajectory_stdout = true`.
  - `is_antigravity_worker` matches both `trajectory_format =
    "antigravity-stream-json"` and `agent = "antigravity"`.
  - `attach_trajectory` extracts only aggregate usage counts from
    `trajectory/stdout.jsonl` for `antigravity-stream-json`, and leaves
    `attempt.trajectory` and `attempt.trajectory_format` as `None` (with no
    `TRAJECTORY_LEFT_OUT` warning) for any Antigravity worker, so neither HTTP
    uploads nor `attempt.pending.json` / `attempt.rejected.json` carry agy
    transcript text.
  - `feed_lines` skips lines that are not valid UTF-8 (such as a mid-character
    truncation on a killed run) instead of dropping all usage.
  - `handoff_body` takes `FallbackKind` and `exit_code`: for Antigravity
    workers (`FallbackKind::Antigravity`, covering both `stdout.jsonl` and
    `worker.log` when `trajectory_stdout` is off), it never tails `stdout` or
    `worker.log` and never reads `result.response` or `result.error`; it builds
    the fallback handoff solely from the last `result` event's `status` and
    `finished_reason`, the exit status and the local log path(s).
  - `gc::sweep_job` keeps an Antigravity job's `trajectory/stdout.jsonl` to
    `job_dir_retention_days` rather than `uploaded_retention_days`.
  - Unit and supervisor tests verify HTTP request payloads directly (so
    disabling the client guard fails the test even with the server guard
    intact) and verify zero marker leakage across `stdout.jsonl`, `worker.log`
    and killed-before-`result` runs.
- `crates/autobahn-server/src/service/accounting.rs`, `src/web/usage.rs`,
  `src/web/app.rs`, `src/web/mod.rs`, `web/src/`, `crates/autobahn-server/web-dist/`:
  - `UsageTotals` adds `with_cost: usize` and changes `cost_usd` to
    `Option<f64>` (`None` when `with_cost == 0`). `WorkerUsage` in
    `project_usage` adds `attempts_with_cost: usize` and returns
    `cost_per_accepted_task_usd: None` when no attempt in the group has a cost.
  - `DaySpend`, `HeatDay` and `OverviewRow` carry optional cost (`Option<f64>`)
    plus `records` / `with_cost` (`spend_records` / `spend_with_cost`).
  - `/t/REF`, `/usage`, `/p/KEY`, `/` and the heatmaps render `-` or `unknown`
    when no record is costed and append the costed count (e.g. `4.00 (1/2)`)
    when only some records have a cost. Regenerated `web/src/lib/types/api.ts`
    and rebuilt `crates/autobahn-server/web-dist/`.
- `crates/autobahn-server/src/service/training.rs`, `src/service/mod.rs`,
  `src/main.rs`, `debian/autobahn-admin`:
  - Server defense-in-depth in `record_attempt`: drops `trajectory` and
    `trajectory_format` for `antigravity-stream-json` or `agent =
    "antigravity"` even on training-opted-in projects.
  - Added `Service::backfill_attempt_usage`, `parse_backfill_jsonl`,
    `write_backfill_jsonl`, `read_backfill_jobs_dir` and the admin CLI
    subcommand `autobahn-server attempt-backfill-usage --jobs-dir DIR | --jsonl
    FILE [--dry-run] [--print-jsonl]` (invoked via `sudo autobahn-admin`).
    Matches `attempts.job_id` (falling back to `handoffs.session_id` when
    `attempts.job_id IS NULL`), refuses to overwrite any attempt with any usage
    column set, skips any whole record with negative/non-finite/over-limit
    counts (reporting the fields so the input can be corrected and rerun),
    warns on missing `turns` or a model mismatch against the matched attempt,
    extracts `duration_seconds`, and supports `--jobs-dir DIR --print-jsonl`
    without opening a database.
- `README.md`, `docs/design.md`, `CHANGELOG.md`: documented the exact agy
  worker settings and behavior, `attempt-backfill-usage` (`turns` and
  `--print-jsonl`), the `Upgrading from 0.1.27` warning, and the uncosted cost
  representation.

## Decisions

- **No agy transcript text reaches the server (attempts or fallback handoffs)**:
  Setting `trajectory_format` + `trajectory_stdout = true` without a guard
  would upload `trajectory/stdout.jsonl` and store it in `attempts.trajectory`
  on training-opted-in projects; without a fallback-handoff guard, a worker
  that wrote no `.autobahn-handoff.md` would send up to 8 KiB of raw stream
  from `stdout.jsonl` or `worker.log` (including `tool_info.output`, `response`
  and `error`). Both `autobahn-client` (`attach_trajectory` and `handoff_body`)
  and `autobahn-server` (`record_attempt`) keep agy transcript text out for
  both `trajectory_format = "antigravity-stream-json"` and `agent =
  "antigravity"`. Whether Gemini transcripts may be stored or exported is the
  owner's decision and is not made here.
- **Per-turn summary (`turns.rs`) left unsupported**: Antigravity's stream-json
  events do carry tool names, parameters, tool output and subagent information,
  so the format itself is not lacking that metadata. However, no agy transcript
  reaches the server (usage-only upload), so `record_attempt` has no stream to
  parse into `attempt_turns`, and there is no recorded list price for these
  models (`cost_split`).
- **Session id (`conversation_id`) not stored on `attempts`**: The `attempts`
  table has no `session_id` column (`AttemptRow::into_attempt` in
  `crates/autobahn-server/src/service/training.rs` hardcodes `session_id:
  None`), and `agent.session_id` on supervisor claims and handoffs is reserved
  for the dispatch job id (used by recovery and attempt groups). No schema
  migration was added; `conversation_id` from backfill inputs is recorded in
  the `usage_backfilled` audit event when present.
- **No invented cost; uncosted work never shown as `$0.00`**:
  `list_price_per_mtok` in `crates/autobahn-types/src/turns.rs` only has fitted
  prices for `claude-opus-5-5` and `claude-sonnet-5-5`. `cost_usd` stays `None`.
  Following the scorecard's rule, `UsageTotals`, `WorkerUsage`, `DaySpend`,
  `HeatDay` and `OverviewRow` leave cost absent when no record in the group has
  a cost, and carry the costed count (`with_cost` / `attempts_with_cost` /
  `spend_with_cost`) so partially costed groups show `(costed/total)` beside
  the cost.
- **Admin command over client subcommand for backfill (with `--print-jsonl`)**:
  Chose `autobahn-server attempt-backfill-usage` (run via `sudo autobahn-admin`)
  over an `autobahn-client` subcommand because existing attempt mutations are
  admin commands with direct SQLite access and audit events, avoiding a new
  HTTP mutation surface on agent tokens. `--jobs-dir DIR --print-jsonl` opens
  no database so the lead can extract counts on the worker machine and pipe
  only `{job, model, conversation_id, duration_seconds, turns, usage}` over SSH
  into `sudo autobahn-admin attempt-backfill-usage --jsonl -`.

## Ruled out

- **Uploading agy's stream and dropping it on the server**: The server would
  still have received the transcript over the wire. Reopen only if the owner
  approves sending agy transcripts to the server.
- **Adding `antigravity-stream-json` to `turns.rs` now**: Unused while
  `autobahn-client` sends usage-only (no transcript reaches `record_attempt`)
  and there is no recorded list price for these models. Reopen if the owner
  decides to send/summarize agy trajectories (or compute per-turn summaries
  client-side) and wants per-turn breakdowns.
- **Overwriting `agent.session_id` with `conversation_id` on supervisor
  handoffs/claims**: Breaks job-id correlation in supervisor recovery and
  attempt groups. Reopen only if `attempts` gets a dedicated
  `agent_session_id` column.
- **`autobahn-client` subcommand + HTTP PATCH endpoint for backfill**: Adds an
  authenticated mutation route for a one-off operator backfill. Reopen if
  non-operators without SSH access to the server host need to backfill usage.

## Verification

All commands run with `GIT_CONFIG_*` unset in the job environment:

- `cargo fmt --all -- --check`: clean.
- `cargo clippy --workspace --all-targets -- -D warnings`: clean.
- `cargo test -p autobahn-types`: passed.
- `cargo test -p autobahn-server`: passed.
- `cargo test -p autobahn-client --lib`: passed.
- `cargo test -p autobahn-client --test dispatch`: passed.
- `bash scripts/ci-web.sh`: eslint, prettier, svelte-check, 151/151 vitest
  tests, Vite build and `web-dist` diff check all clean.

Mutation checks (every new/changed test seen red under a targeted mutation,
then reverted):

- Extraction (`autobahn-types`): `agy_finished_run_uses_result_without_double_counting_steps`,
  `agy_quota_error_result_keeps_usage_without_double_counting`,
  `agy_killed_before_result_sums_steps`, `agy_ignores_non_json_lines`,
  `agy_sums_are_capped_and_invalid_values_dropped` (verified in round 1).
- `antigravity_stream_requires_trajectory_stdout`: red when `!self.trajectory_stdout`
  check in `WorkerConfig::check` was disabled.
- `an_over_long_or_non_utf8_usage_line_is_skipped` and
  `non_utf8_line_in_agy_log_keeps_step_usage`: red when `feed_lines` returned
  `None` on invalid UTF-8 instead of skipping the line.
- `agy_fallback_handoff_omits_transcript_and_keeps_metadata`: red when
  `handoff_body` forced `FallbackKind::Standard`.
- `sweep_keeps_agy_usage_only_trajectory_past_uploaded_retention`: red when
  `gc::sweep_job` passed `false` for `usage_only_trajectory`.
- `agy_worker_records_usage_without_transcript_content`: red when
  `attach_trajectory`'s `is_antigravity_worker` guard was disabled while the
  server guard stayed intact.
- `agy_worker_without_handoff_stdout_leaks_no_transcript`,
  `agy_worker_without_handoff_worker_log_leaks_no_transcript`,
  `agy_worker_killed_before_result_leaks_no_transcript`: all three red when
  `Sup::fallback_kind` returned `FallbackKind::Standard`.
- `uncosted_and_partially_costed_groups_never_show_as_free`: red when
  `project_usage` dropped `&& w.attempts_with_cost > 0`.
- `usage_pages_and_scorecard_show_tokens_for_an_attempt_without_cost`: red when
  `UsageRow::new` formatted `None` cost as `"0.00"`.
- Web tests (`format.test.ts`, `overview.test.ts`, `usage.test.ts`,
  `heatmap.test.ts`): red when `costSummary` returned `"0.00"` for `null`, and
  red when `Heatmap.svelte`'s uncosted summary guard was disabled.
- `backfill_validation_warnings_and_model_mismatch`: red when
  `backfill_attempt_usage` bypassed the `invalid_usage_reasons` skip.
- `backfill_session_fallback_job_id_guard_ambiguous_and_all_usage_columns`: red
  under each of: removing `AND a.job_id IS NULL` in `find_attempts_for_job`,
  removing `|| self.cost_usd.is_some()` in `BackfillMatch::has_usage` (caught
  on dry run), and misrouting `report.ambiguous += 1`.
- `attempt_backfill_usage_through_the_binary`: red when the `--print-jsonl`
  early return before `Service::open` was disabled.

## Left to do

- Upgrade `autobahn-server` and every `autobahn-client` before setting
  `trajectory_format = "antigravity-stream-json"` and `trajectory_stdout = true`
  in `client.toml`.
- Extract counts on the worker machine with `autobahn-server
  attempt-backfill-usage --jobs-dir ~/.local/state/autobahn/jobs --print-jsonl`
  and pipe to `sudo autobahn-admin attempt-backfill-usage --jsonl - --dry-run`
  on the server; inspect warnings/output, then rerun without `--dry-run`.
