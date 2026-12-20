---
status: no-go
opened: 2026-12-19
updated: 2026-12-20
task: AB-1395
branch: task/ab-1395
prs: [253]
---
# Upload Antigravity (agy) trajectories for the training export: no-go pending owner consent

## Goal

AB-1395: decide whether agy attempts upload a trajectory, and if so define
the format and the opt-in behaviour, so a training export can include agy
attempts; otherwise record a no-go with a reopen condition. Today
`trajectory_format = "antigravity-stream-json"` is usage-only: the client
extracts token and turn counts and sends no transcript text, and the server
drops any transcript for an Antigravity attempt even on a project opted in
to training (`README.md`, worker settings;
`docs/journal/2026-12-15-agy-token-usage.md`, AB-592). Pi and Claude Code
workers upload their trajectory for opted-in projects
(`crates/autobahn-server/src/dataset.rs`, `training-export`).
`docs/agents.md` ("Antigravity as a worker: what was tried") had listed
"a transcript trajectory upload (AB-1395)" among what was not checked.

## Result: no-go

Keep agy usage-only. No behaviour and no code change; this entry records the
decision, the reason, what enabling would take, and the reopen condition.

## Why

1. **The decision was reserved to the owner, and no approval exists.**
   AB-592: "Whether Gemini transcripts may be stored or exported is the
   owner's decision and is not made here" (Decisions) and, for exactly this
   change, "Reopen only if the owner approves sending agy transcripts to the
   server" (Ruled out). AB-1395 asks engineering to decide and explicitly
   accepts a no-go; it records no owner approval, and none is in the tree.
   Owner decisions recorded since AB-592 are about which models `agy` may
   run — the Claude model ids became selectable as `model` ("the owner,
   2026-12-18", `docs/agents.md`) — and about storing the resumable
   conversation id, id only (`docs/journal/2026-12-18-agy-session-id.md`,
   AB-1394). Neither consents to a transcript upload.
2. **The question is consent, not engineering.** An agy transcript is a
   Gemini (or Claude-routed) model's full output plus every tool parameter
   and tool output (`tool_info.output`, `response`, `error`; AB-592
   Decisions), and in always-proceed mode agy also runs built-in browser,
   web-search, image-generation, scheduling and subagent tools, so third
   parties' text can enter the stream (`docs/agents.md`, "Findings"). The
   export already treats model terms as a real constraint —
   `--exclude-models` is for "models whose terms do not allow training on
   their output" (`crates/autobahn-server/src/dataset.rs`) — but it filters
   at export time only. AB-592 put its guard at `record_attempt`
   (`crates/autobahn-server/src/service/training.rs`, `usage_only_format`)
   precisely so nothing crosses the wire before the owner answers.
3. **Waiting is cheap; being wrong is not.** Usage counts can be recovered
   later from the local `trajectory/stdout.jsonl` (`autobahn-server
   attempt-backfill-usage --jobs-dir … --print-jsonl`, AB-592), and `gc`
   keeps that file to `job_dir_retention_days` rather than
   `uploaded_retention_days` for exactly that reason
   (`crates/autobahn-client/src/gc.rs`, `usage_only_trajectory`). Deferring
   the upload therefore loses no usage data. An uploaded transcript cannot
   be un-shared: it lands in `attempts.trajectory` (zstd-compressed,
   `docs/journal/2026-12-12-compress-attempt-content.md`), in every later
   export, and in database backups.

## What enabling would take (so a reopen is small)

Once the owner approves, the change is contained — this is a decision
blocker, not an engineering one:

- Client: remove the usage-only branch of `attach_trajectory`
  (`crates/autobahn-client/src/dispatch.rs`, `is_antigravity_worker`) so
  `trajectory` and `trajectory_format` are set as for other formats. The
  fallback-handoff guard (`handoff_body`, `FallbackKind::Antigravity`;
  `crates/autobahn-client/src/supervisor.rs`) hides transcript tails from
  handoffs, not uploads; keep or lift it per the approval's wording.
- Server: remove the `usage_only_format` drop in `record_attempt`
  (`crates/autobahn-server/src/service/training.rs`). Storage then follows
  the project's training opt-in as for `pi-session-jsonl` and
  `claude-stream-json`, capped at `MAX_TRAJECTORY_BYTES` = 16 MiB and
  stored zstd-compressed, with no further change.
- Export: add an `agy_messages(stream, prompt)` converter beside
  `claude_messages` and `pi_messages` and accept the format in `messages()`
  (`crates/autobahn-server/src/dataset.rs`), which today answers
  "trajectory format not supported" for every other format. The label is
  the existing constant `autobahn_types::ANTIGRAVITY_STREAM`
  (`"antigravity-stream-json"`); the events carry tool names, parameters,
  tool output and subagent information, so the format itself is adequate
  (AB-592, Decisions).
- `gc`: drop the usage-only special-casing
  (`crates/autobahn-client/src/gc.rs`, `usage_only_trajectory` and
  `trajectory_uploaded`), so an uploaded `stdout.jsonl` is pruned at
  `[gc] uploaded_retention_days` like other formats.
- Turns and price: add `antigravity-stream-json` to
  `crates/autobahn-types/src/turns.rs`, whose header records why it is
  unsupported today; a recorded list price for the Gemini models
  (`list_price_per_mtok`) is needed before per-turn cost is meaningful.
- Export policy: decide `--exclude-models gemini-*` (or confirm Gemini
  output may be trained on), and how agy's Claude-routed ids interact with
  exclusion, `served_models` and `model_mismatch` (`dataset.rs` header;
  `docs/inference-gateway.md` A3).
- Tests: the AB-592 tests encode today's behaviour and must be flipped on
  purpose, keeping their mutation checks
  (`agy_worker_records_usage_without_transcript_content`,
  `agy_fallback_handoff_omits_transcript_and_keeps_metadata`,
  `sweep_keeps_agy_usage_only_trajectory_past_uploaded_retention`,
  `agy_worker_without_handoff_*_leaks_no_transcript`, the `gc` usage-only
  tests), plus converter and export tests for the new format.

## Numbers

- None measured: the blocker is consent, not performance or format
  support.
- Scope of what would start flowing: the first successful headless agy task
  (AB-534, PR #155) used 228k input, 25.6k output and 2.05M cache-read
  tokens in 806 s (`docs/agents.md`), and the stream holds every step's
  parameters and tool output; the server caps a stored trajectory at 16 MiB
  (`MAX_TRAJECTORY_BYTES`, `crates/autobahn-server/src/service/training.rs`).

## Decisions

- **No-go rather than implement-and-wait.** The task accepts either
  outcome. Implementing the upload before the owner answers would reverse a
  guard shipped days earlier (2026-12-15) for exactly this reason
  (`docs/journal/2026-12-15-agy-token-usage.md`), and the repository rule is
  that a recorded dead end is not crossed without new evidence
  (`AGENTS.md`; `docs/journal/README.md`).
- **No new setting now.** A `client.toml` switch such as
  `upload_trajectory = false` would add a configuration surface whose
  "true" is unapproved; the approval itself, once given, is the trigger to
  build the real thing.

## Ruled out

- **Implement the upload now because pi and Claude Code workers upload**:
  consistency does not supply the consent AB-592 reserved. agy differs: its
  transcript is a third-party model's output, collected through Antigravity,
  with unrestricted built-in web and browser tools in always-proceed mode
  (`docs/agents.md`). Reopen: the owner approves sending agy transcripts to
  the server.
- **Upload only agy attempts that ran a Claude-routed model id
  (`claude-*-5-5` through agy)**: the 2026-12-18 owner decision makes those
  ids selectable as `model`; it says nothing about transcripts, and the
  stream is Antigravity's own event envelope whatever model is routed.
  Reopen: the owner approves that narrower class by name.
- **Upload the stream and let the server or the export drop it**: already
  ruled out in AB-592 — the transcript still crosses the wire — and
  `--exclude-models` likewise filters at export, not at upload. Reopen:
  only together with the approval in the first bullet.

## Reopen condition

Concrete and single: the owner records — in a task or a journal line — that
Antigravity transcript text may be sent to the server, and says whether
that covers fallback handoffs and the Claude-routed model ids. Then
implement per "What enabling would take" in a new entry that supersedes
this one (a terminal entry is never reopened in place,
`docs/journal/README.md`), and mark this entry `superseded` with
`superseded_by`. That same approval also reopens AB-1394's ruled-out
"reading the conversation id server-side from an uploaded stream"
(`docs/journal/2026-12-18-agy-session-id.md`).

## Left to do

- Nothing follows from this decision itself. `docs/agents.md` now points
  here from its "Not checked" line. Related but separate: AB-1393
  (interactive runs record the display name, not the model id) and AB-1396
  (agy exit code after a failed turn; job timeout on a hung run).

## Verification

Docs-only change: `git show --stat` on the entry's commit touches
`docs/journal/2026-12-19-agy-trajectory-upload.md`,
`docs/journal/README.md` and `docs/agents.md`, no `crates/`;
`.autobahn/pre-handoff` passes. Greps behind "no approval exists in the
tree" (run 2026-12-19, all in this checkout):

- `grep -rn -i gemini docs/journal/` — outside `~/.gemini` config paths,
  only AB-592's owner-decision line;
- `grep -rn "AB-1395" .` — only `docs/agents.md` (before this change);
- `grep -rn -i "owner" docs/journal/2026-12-15-agy-token-usage.md` and
  reading `CHANGELOG.md` and `docs/agents.md` Antigravity sections find no
  approval to upload agy transcripts.
