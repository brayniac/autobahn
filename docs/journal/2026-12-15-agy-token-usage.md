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
scorecard. Record token and turn counts for `agy` workers without uploading
their transcripts, verify that usage pages and the scorecard display tokens for
attempts with no cost, document the worker settings, and give the lead a safe
backfill command for past attempts.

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
  `antigravity-stream-json` is omitted from the per-turn breakdown.
- `crates/autobahn-client/src/dispatch.rs`, `crates/autobahn-client/src/gc.rs`,
  `crates/autobahn-client/src/config.rs`,
  `crates/autobahn-client/tests/dispatch.rs`: made `antigravity-stream-json`
  usage-only in `attach_trajectory` (extracts `attempt.usage` from
  `trajectory/stdout.jsonl`, leaves `attempt.trajectory` and
  `attempt.trajectory_format` as `None`, emits no `TRAJECTORY_LEFT_OUT`
  warning), updated `gc` rule 7 (`trajectory_uploaded`) so an unuploaded
  usage-only `trajectory/stdout.jsonl` is kept to `job_dir_retention_days`
  rather than `uploaded_retention_days`, and added unit and supervisor tests
  confirming usage is recorded with no transcript content even on a
  training-opted-in project.
- `crates/autobahn-server/src/service/training.rs`,
  `crates/autobahn-server/src/service/mod.rs`,
  `crates/autobahn-server/src/main.rs`,
  `crates/autobahn-server/debian/autobahn-admin`:
  - Server defense-in-depth in `record_attempt`: drops `trajectory` and
    `trajectory_format` for `antigravity-stream-json` even if a caller sends
    one on a training-opted-in project, while still extracting usage.
  - Added `Service::backfill_attempt_usage`, `parse_backfill_jsonl`,
    `read_backfill_jobs_dir` and the admin CLI subcommand
    `autobahn-server attempt-backfill-usage --jobs-dir DIR | --jsonl FILE
    [--dry-run]` (invoked via `sudo autobahn-admin`). Matches each job id to
    `attempts.job_id` (falling back to `handoffs.session_id` when `job_id` is
    NULL), refuses to overwrite any attempt with any usage column already set
    (checked in Rust and in the SQL `UPDATE ... WHERE ... IS NULL`), supports
    `--dry-run`, accepts `--jsonl -` for stdin, is idempotent on repeat, and
    records a `usage_backfilled` event per filled attempt.
- `crates/autobahn-server/tests/training.rs`, `tests/cli.rs`,
  `tests/scorecard.rs`, `tests/web.rs`: tests covering server-side agy
  trajectory dropping, backfill (dry run, refusing overwrite, repeated run,
  job with no attempt, `--jobs-dir` and `--jsonl` / stdin, duplicate job ids),
  and confirming the scorecard and web usage pages (`/usage.json`,
  `/p/KEY/usage.json`, `/heatmaps.json`, `/t/REF`) display tokens for attempts
  with `cost_usd: None`.
- `README.md`, `docs/design.md`, `CHANGELOG.md`: documented the agy worker
  `trajectory_format` / `trajectory_stdout` settings and
  `attempt-backfill-usage`.

## Decisions

- **Usage-only upload (no transcripts stored or exported)**: Setting
  `trajectory_format` + `trajectory_stdout = true` without a guard would cause
  `attach_trajectory` to upload `trajectory/stdout.jsonl` and `record_attempt`
  to store it in `attempts.trajectory` on training-opted-in projects
  (`dataset.rs` would skip `sft` with `"trajectory format not supported"`, so
  it would not export today, but the raw transcript would be stored on the
  server). Both the client (`attach_trajectory`) and the server
  (`record_attempt`) now keep transcript content out for
  `antigravity-stream-json`.
- **Per-turn summary (`turns.rs`) left unsupported**: `step_update` events
  carry per-call token counts, but what is known of them lacks tool call
  names/ids and tool result byte counts (`tools`, `top_context_adders`),
  subagent thread ids (`subagent`, per-thread `context_growth`) and per-turn
  costs / list prices (`cost_split`). In addition, `autobahn-client` sends no
  trajectory for `antigravity-stream-json`, so `record_attempt` does not run
  `turns::breakdown`.
- **Session id (`conversation_id`) not stored on `attempts`**: The `attempts`
  table (`migrations/0003_training.sql` through `0021_project_merge.sql`) has
  no `session_id` column (`AttemptRow::into_attempt` in
  `crates/autobahn-server/src/service/training.rs` hardcodes `session_id:
  None`), and `agent.session_id` on supervisor claims and handoffs is reserved
  for the dispatch job id (used by recovery and attempt groups). No schema
  migration was added; `conversation_id` from backfill inputs is recorded in
  the `usage_backfilled` audit event when present.
- **No invented cost**: `list_price_per_mtok` in
  `crates/autobahn-types/src/turns.rs` only has fitted prices for
  `claude-opus-5-5` and `claude-sonnet-5-5`. `cost_usd` stays `None`.
  Audited and tested `service/scorecard.rs`, `service/accounting.rs`,
  `web/usage.rs`, `web/mod.rs` and the Svelte components (`Scorecard.svelte`,
  `UsageTables.svelte`, `Usage.svelte`, `Heatmap.svelte`): all already display
  tokens when `cost_usd` is `None` (`Scorecard` shows `tokens_per_accepted_task`
  with `cost_per_accepted_task_usd: null` rendered as `-`; `/t/REF` shows token
  count and `unknown` cost).
- **Admin command over client subcommand for backfill**: Chose
  `autobahn-server attempt-backfill-usage` (run via `sudo autobahn-admin`)
  over an `autobahn-client` subcommand. Existing attempt mutations in autobahn
  (`attempt-set-model`, `training-backfill-usage`, `attempts-compress`) are
  admin commands with direct SQLite access and audit events; `POST /api/attempts`
  is insert-only, so a client subcommand would require a new HTTP mutation
  endpoint and permission surface for agent tokens. Supporting `--jsonl -`
  lets the lead pipe extracted counts over SSH without copying raw `worker.log`
  files onto the server, while `--jobs-dir` handles local log directories
  directly.

## Ruled out

- **Adding `antigravity-stream-json` to `turns.rs` with token-only turns**:
  Without subagent ids, interleaved subagent steps would distort
  `context_growth`, and `tools`/`top_context_adders`/`cost_split` would all be
  empty; also unused while agy uploads usage-only. Reopen if agy's stream
  schema exposes tool/subagent metadata and the owner decides to store or
  summarize agy trajectories.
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
- `cargo test -p autobahn-types`: 33 passed (29 unit, 4 integration), 0 failed.
- `cargo test -p autobahn-server`: 443 passed, 0 failed, 4 ignored.
- `cargo test -p autobahn-client --lib`: 294 passed, 0 failed, 1 ignored.
- `cargo test -p autobahn-client --test dispatch agy_worker_records_usage_without_transcript_content`: 1 passed, 0 failed.

Mutation checks (every new test seen red under a targeted mutation, then
reverted):

- `agy_finished_run_uses_result_without_double_counting_steps`: red when
  `LineExtractor::finish` returned `self.sum` instead of `agy_result`.
- `agy_quota_error_result_keeps_usage_without_double_counting`: red when
  `agy_line` skipped `result` events with `status == "error"`.
- `agy_killed_before_result_sums_steps`: red when `LineExtractor::finish`
  returned `Usage::default()` when `agy_result` was `None`.
- `agy_ignores_non_json_lines`: red when `LineExtractor::feed` called
  `.unwrap()` on `serde_json::from_str`.
- `agy_sums_are_capped_and_invalid_values_dropped`: red when `agy_line`
  removed `.min(MAX_COUNT)`.
- `antigravity_stream_attaches_usage_only_without_transcript`: red when
  `attach_trajectory`'s `ANTIGRAVITY_STREAM` branch was disabled.
- `usage_only_trajectory_does_not_count_as_uploaded`: red when
  `gc::trajectory_uploaded` ignored `usage_only`.
- `agy_worker_records_usage_without_transcript_content`: red when
  `attach_trajectory` omitted `usage_of_files` for `ANTIGRAVITY_STREAM`.
- `antigravity_trajectory_is_never_stored_or_exported_even_when_sent`: red
  when `record_attempt` forced `usage_only_format = false`.
- `backfill_attempt_usage_dry_run_no_overwrite_repeat_and_missing` and
  `attempt_backfill_usage_through_the_binary`: red when `dry_run` opened a
  write transaction, and red when `m.has_usage()` guard was disabled.
- `tokens_without_cost_are_shown_and_cost_stays_absent`: red when
  `scorecard.rs` gated token counting on `a.cost_usd.is_some()`.
- `usage_pages_and_scorecard_show_tokens_for_an_attempt_without_cost`: red
  when `accounting::UsageCols::usage` dropped rows with `cost_usd.is_none()`.

## Left to do

- Lead updates `client.toml` for agy workers (`trajectory_format =
  "antigravity-stream-json"`, `trajectory_stdout = true`) after deploying the
  new client and server.
- Lead runs `sudo autobahn-admin attempt-backfill-usage --dry-run` (with
  `--jsonl -` or `--jobs-dir`), inspects the output, then runs it without
  `--dry-run` to backfill past agy attempts in production.
