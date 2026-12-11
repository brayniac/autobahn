---
status: shipped
opened: 2026-12-10
updated: 2026-12-10
task: AB-151
branch: task/ab-151
prs: []
commits: [c4d80e6, f5224fd, 1a1cefc, 6792c64, cfde9b9, f04a7a9, 19e3632, 28847b8, a9427d0, e4c2a34]
---
# Lead-session usage: project-level windows, attribution, usage per day

## Goal

Count the tokens lead sessions use. AB-146 left this out
([2026-12-07-token-accounting.md](2026-12-07-token-accounting.md), Left to
do): a lead session spans many tasks, and attributing its usage to every task
whose dispatch-to-merge window overlaps double-counts. The owner asked for it
before the usage pages (AB-158), so that they show the full spend from their
first version. AB-158 also needs a usage read per day per project.

## What changed

- `crates/autobahn-types/src/lead.rs`: `LeadWindows` reads a Claude Code
  session transcript and returns one `LeadWindow` per UTC day and model for
  the main-thread messages after a mark. Also `NewLeadUsage`, `LeadMark`,
  `RecordedLeadUsage`, shared by client and server. `list_cost_usd` was
  split out of `usage_of_turns` in `crates/autobahn-types/src/turns.rs` so
  both use one price formula.
- Migration 0015: table `lead_usage` (project, actor, session id, model,
  `started_at`/`ended_at` of the first and last message, `recorded_at`, and
  the usage columns of `attempts`). Unique on `(session_id, started_at,
  COALESCE(model, ''))`.
- `crates/autobahn-server/src/service/accounting.rs`: `lead_usage_mark`,
  `record_lead_usage`, `usage_by_day`; `project_usage` gains `lead`
  (totals, attributed, unattributed, sessions); `task_usage` gains
  `lead_windows` and `lead_totals`, and `total` includes them. MCP tools
  `lead_usage_mark`, `record_lead_usage`, `usage_by_day`; HTTP
  `GET /api/projects/{key}/usage/daily`.
- `crates/autobahn-client/src/lead_usage.rs` and the client tool
  `record_lead_usage` in `crates/autobahn-client/src/mcp.rs`, with the
  30-minute cadence (`start_lead_cadence`, one timer per session in
  `LeadCadence`). The result gives `last_message_at` and a `note`.
- The web task page (`crates/autobahn-server/templates/web/task.html`)
  shows attempts, reviews, attributed lead windows and the total on
  separate rows (e4c2a34).
- Skills: lead-resume step 1 and lead-suspend step 4 call
  `record_lead_usage`; the autobahn skill's tool table lists it.
- docs/design.md "Lead-session usage" and "Rollups"; CHANGELOG.

## Findings

- A lead transcript's `assistant` lines carry `timestamp` (RFC 3339, ms),
  `message.id`, `message.model`, `message.usage` and `isSidechain`. Checked
  on `ddad1ad4` (38 MB, the largest lead transcript of this repository in the
  dispatching profile) on 2026-12-10.
- On that transcript, `lead_windows` (release build, throwaway binary, not
  in the tree) returned 3 windows, 1,139 messages, 2,970 input and
  243,847,662 cache-read tokens in 25 ms. A Python sum over distinct
  `message.id` of main-thread, non-`<synthetic>` lines gave the same three
  counts.
- No `message.id` appears in more than one of the 1,505 session transcripts
  in the dispatching profile (64,379 distinct ids; checked 2026-12-10 with
  throwaway Python). So recording two sessions does not count a message
  twice in the transcripts seen so far. I don't know whether any of those
  sessions was resumed with `claude --resume`; see Limits.

## Decisions

- The client reads the transcript; the lead does not pass its usage. A
  model cannot see its own token counts, the transcript has exact
  per-message counts with timestamps, and `subagent_usage` already reads
  transcripts from the same profile. The session id defaults to
  `CLAUDE_CODE_SESSION_ID`, which Claude Code sets for its MCP servers
  (fixture `crates/autobahn-client/tests/fixtures/claude-hook-env.txt`).
  Only counts leave the machine.
- A second recording covers only messages after the session's last recorded
  window; rows are never replaced. The server keeps the mark (latest
  `ended_at` of the session) and the client reads only messages whose first
  line is later. The server skips windows ending at or before the mark (a
  retry of a call whose response was lost) and refuses one straddling it.
  Replacing one row per session was the other option: it gives one window
  as long as the session, so a multi-day session could not be split by day
  and almost no window would overlap only one task. Tests:
  `recording_a_session_twice_does_not_double_count` and
  `transcript_read_after_the_mark_counts_each_message_once` in
  `crates/autobahn-server/tests/lead_usage.rs`;
  `recording_twice_sends_only_new_messages` in
  `crates/autobahn-client/tests/lead_usage.rs`.
- The mark is per session across projects, so a message is never counted
  in two projects. A session's usage between two recordings goes to the
  project named in the later recording; the timer records for the project
  of the session's latest `record_lead_usage` call (28847b8). Before
  28847b8 the timer was keyed by project and session, so a session recorded
  for two projects ran two timers and its usage was split by which timer
  fired first. Test: `one_timer_per_session_records_for_the_latest_project`
  in `crates/autobahn-client/src/lead_usage.rs`.
- A call whose send is refused because another recording moved the mark
  after the call read it (the timer committing between a manual call's
  mark and its send) reads again from the new mark and sends once more
  (28847b8). Without it a lead-suspend call that raced the timer lost the
  minutes before suspend, since the skill says not to retry. Test:
  `a_call_that_races_another_recording_reads_again_from_the_new_mark` in
  `crates/autobahn-client/tests/lead_usage.rs`, which commits a recording
  in an axum middleware just before the client's send.
- The result reports the transcript's latest message time and, with
  nothing new, a note "no new messages since <time>". Claude Code keeps
  the session id it started the MCP server with after `/clear`, so a call
  without `session_id` then reads the old session and records nothing; the
  lead-resume and lead-suspend skills say what that note means and to pass
  `session_id`.
- Windows spanning days are split by message timestamp, in the client: a
  window holds one UTC day's messages, so `usage_by_day` counts a lead
  window on the day of its last message and that is the day of all its
  messages. A window from another caller that spans days counts on its end
  day.
- A window also holds one model, because the row has one `model` column and
  a session can switch models.
- Cadence: the client records on a timer. After a process's first
  successful `record_lead_usage` for a session, a background task records
  the session every 30 minutes until the process exits, so no
  turn waits on it. The lead-resume skill makes that first call, and
  lead-suspend makes a final one. The interval also bounds a window's
  length to about 30 minutes, which makes it more likely to overlap only
  one task. The `notices` hook was the other option; see Ruled out.
- Main thread only. Subagent transcripts are not read and
  `isSidechain: true` lines are skipped, because a reviewer subagent's usage
  is already stored with its review (AB-146). Other subagents a lead starts
  (an Explore search, say) are therefore not counted anywhere.
- Attribution is computed when usage is read, not stored, so changing it
  needs no data migration. A task has one interval per lease: from a
  `task_claimed` event to the task's next `task_released`,
  `task_completed` or `lease_expired` event, or the `task_updated` event
  of a state change, whichever comes first; a lease still held ends at its
  `lease_expires_at` (19e3632). A window counts for a task only if that
  task is the only one with an interval that overlaps it. Computing it at
  read time means a task completed after a window was recorded is still
  attributed correctly. Test:
  `lead_usage_is_attributed_only_to_the_sole_overlapping_task`, which
  covers a released task, a reopened task, a task moved to blocked while
  leased, a lease that expired and was swept before the task was edited and
  claimed again, and a window spanning two leases of one task. Mutations
  added in review round 2: not matching `lease_expired`, and allowing only
  one span per window, each fail it.
- The first version used one span per task, from the first `task_claimed`
  to the last `task_completed`, open-ended for a task not done. A task
  claimed and released to ready kept an open span and blocked or took
  attribution from then on, and a reopened task spanned the time it sat
  unclaimed. Replaced in 19e3632.
- A claim while an interval is open (a reclaim after an expiry the sweep
  has not recorded yet) continues the interval, because the old lease's
  expiry time is not in the events.
- Recording writes no event: at one call per 30 minutes per lead it would
  fill the activity feed.
- A held actor cannot record lead usage (`refuse_held_project_write`, as
  for other project-level writes), and an actor cannot record into or read
  the mark of a session another user recorded. Actors with `can_claim` off
  may record: the gate is on held only, as AB-156 has for project-level
  rows.
- A window ending more than an hour after the server's time is refused
  (a9427d0). The mark is the session's latest `ended_at`, so one future
  window would make every later window look recorded until then. The hour
  allows for clock skew between the lead's machine and the server.

## Ruled out

- Recording from the `notices` hook (`SessionStart`, `UserPromptSubmit`,
  `Stop` in `plugins/autobahn-skills/hooks/hooks.json`). The hook process
  gets the session id and transcript path but not the project key, and
  `autobahn-client notices` is documented to need no server or token
  (`crates/autobahn-client/src/notices.rs`), so a server call there would
  add a network wait to every prompt or a detached process per turn. Reopen
  if the client learns a session's project without being told, or if leads
  that never call `record_lead_usage` turn out common.
- The lead passing its own usage: it cannot read its token counts, and a
  value it types cannot be checked. Reopen if Claude Code exposes usage to
  the session.
- Replacing a session's row on each recording (above).
- Attributing a window to every overlapping task: counts it once per task,
  the double count AB-146 named.
- Counting subagent transcripts: double-counts reviews. Reopen if reviews
  stop recording their own usage, or with a way to tell review subagents
  from others (their `agent-<id>.meta.json` `description`, for example).
  Reopened by AB-181 ([2026-12-11-review-usage.md](2026-12-11-review-usage.md)):
  reviews mostly did not record their usage, and subagent transcripts are
  now read with a mark per agent that a review's window also moves.

## Limits

- Claude Code leads only. A Codex or pi lead session is not read.
- If `claude --resume` writes earlier messages into a new session file
  under a new id, those messages would be counted again under the new
  session. The 1,505 transcripts checked share no message id, but I don't
  know whether any was a resumed session.
- Two messages whose first lines have the same millisecond timestamp, one
  written before a recording and one after, would leave the second
  uncounted. The timer can record mid-response, after a message's first
  line and before its last; the later lines are then skipped. The lines of
  one message carry the same usage: on the 100 most recently modified
  transcripts in the dispatching profile (2026-12-10, throwaway Python),
  7,295 messages had more than one line, none with `output_tokens` growing
  between lines, and one with input or cache counts differing between
  lines.
- `api_ms` is NULL: a transcript does not record it.
- A lead that runs `/clear` and does not pass `session_id` records nothing
  for the new session until it does; the result's note is the only sign.
- Lead usage is not in `/metrics`.
- `usage_by_day` reads every row of the project and buckets in Rust. Fine
  at this repository's scale (hundreds of attempts); reopen with an index
  on `created_at` if a project's rows reach the hundreds of thousands.

## Verification

- On f04a7a9, 2026-12-10: `cargo fmt --all -- --check` clean;
  `cargo clippy --workspace --all-targets --locked -- -D warnings` clean;
  `cargo test --workspace --all-targets --locked` exit 0, no failures.
- Mutations, each failing exactly its test in
  `crates/autobahn-server/tests/lead_usage.rs` (run on the code committed
  in f5224fd, then reverted): attributing to the first overlapping task
  instead of the only one fails
  `lead_usage_is_attributed_only_to_the_sole_overlapping_task`; skipping
  no already-recorded window fails
  `recording_a_session_twice_does_not_double_count`; putting every row on
  day 0 fails `usage_by_day_sums_attempts_reviews_and_lead_windows`.
- On 9858a18 (code as in e4c2a34), 2026-12-10: `cargo fmt --all -- --check`
  clean; `cargo clippy --workspace --all-targets --locked -- -D warnings`
  clean; `cargo test --workspace --all-targets --locked` exit 0, no
  failures. origin/main was still e48ef59, so no rebase was needed.
- Review round 1 fixes, each with a test seen failing under the stated
  mutation (run, then reverted):
  - Restoring the first version's `accounting.rs` (one span per task)
    fails `lead_usage_is_attributed_only_to_the_sole_overlapping_task`
    (C gets 3,072 tokens instead of 1,024). Dropping `task_updated` state
    changes from the lease events fails it on F, and ending every open
    interval at `i64::MAX` fails it on E.
  - Starting a timer on every call (`LeadCadence::set` always `true`)
    fails `one_timer_per_session_records_for_the_latest_project`.
  - Removing the raced-send retry fails
    `a_call_that_races_another_recording_reads_again_from_the_new_mark`.
  - Never producing the "no new messages since" note fails
    `recording_twice_sends_only_new_messages`.
  - `if false` around `refuse_held_project_write` fails
    `http::record_lead_usage_refuses_a_held_actor_and_another_users_session`.
  - Removing the one-hour bound fails `a_window_in_the_future_is_refused`.
  - Removing the "Lead (attributed)" row fails
    `task_page_renders_markdown_and_escapes_raw_html` in
    `crates/autobahn-server/tests/web.rs`.
  - `a_worker_process_refuses_record_lead_usage` in
    `crates/autobahn-client/src/mcp.rs` covers the worker refusal.
