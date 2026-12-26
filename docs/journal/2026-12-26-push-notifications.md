---
status: shipped
opened: 2026-12-26
updated: 2026-12-26
task: AB-2530
branch: task/ab-2530
prs: []
commits: [5265258, 84abfa8, 04258d9]
---
# Push notifications for owner questions and lead alerts

## Goal

The owner answers questions from unattended leads in the web inbox
(AB-2529, `2026-12-26-owner-questions.md`), and needs to be told that one
waits without watching the inbox. Design: AB project doc
`design/lead-sessions-in-tmux` (version 8), section 6 ("Push notification")
and the decided Q11 (a): a notify command and a notify URL, either or both.

## What changed

- Migration `crates/autobahn-server/migrations/0030_notifications.sql`:
  table `notifications` with the design's columns plus `state`,
  `delivered`, `failed_at` and `created_at`. Commit 5265258.
- `crates/autobahn-server/src/service/notifications.rs`: the outbox.
  `queue_question_notification` (called from `ask_owner` in its
  transaction, `service/questions.rs`), `queue_lead_alert` (for AB-2531),
  `due_notifications`, `record_notification_attempt` (sent, retry or
  failed), `mark_due_notifications_unsent`, `failed_notifications`. The
  payload type and `Payload::render` (public URL, minimal mode). Commit
  5265258.
- `crates/autobahn-server/src/notify.rs`: `NotifyConfig` and `drain`,
  which runs the command with `tokio::process::Command` (no shell, payload
  on stdin, 10 s timeout, output logged) and POSTs with reqwest. Commit
  5265258.
- `src/main.rs`: `serve` flags `--notify-command`, `--notify-url`,
  `--public-url`, `--notify-payload` with env equivalents; `drain` runs in
  the 60 s lease-sweeper loop. Commit 5265258.
- Web UI: `InboxData.notifications` and `InboxNotification`
  (`src/web/app.rs`, `inbox_data` in `src/web/mod.rs`), the "Failed
  notifications" section of `web/src/pages/Inbox.svelte`, `web-dist/`
  rebuilt. Commit 04258d9.
- Tests: `tests/notifications.rs` (stub command script and a local axum
  listener on a manual clock), `inbox_lists_failed_notifications` in
  `tests/web.rs`, `web/test/inbox.test.ts`, and the 0030 rollback steps in
  `tests/memory_schema.rs`. Commits 84abfa8, 04258d9.
- Docs: "Push notifications" in `docs/design.md` (under "Owner
  questions"), "Push notifications" and the `server.env` lines in
  `README.md` (the server has no README of its own; its flags are
  documented in the root README), CHANGELOG.

## Decisions

- Coalescing holds the first notification for its 2 minute window: a new
  `owner_question` row is due at `created_at + 2 min`, and a question on the
  same project joins a pending, untried row younger than 2 minutes. Reason:
  sending the first question at once and coalescing only later ones would
  send two pushes for a burst of two. Cost: a push is up to 2 minutes late,
  plus up to 60 s of loop interval. Reopen if the owner wants the first
  question sent at once.
- Coalescing is per project across tasks, as the design says. Each payload
  question carries its own `task`, which the design's payload lacks, and
  `url` is the question's card for one question and `/inbox` for several.
- "First 200 characters" is taken literally: the first 200 characters of
  the trimmed question, no ellipsis.
- The row stores the full payload with paths; `--public-url` and
  `--notify-payload` are applied at delivery. Reason: changing a flag and
  restarting changes what pending rows send, and the minimal mode never
  depends on what was stored.
- With both channels, a row is sent once both took it, and `delivered`
  records each channel that did, so a retry does not repeat a channel that
  succeeded. The design's columns have nothing for this; one JSON column
  was the smallest addition.
- With no channel configured, a due row becomes `unsent` instead of
  staying pending. Reason: otherwise setting a flag later would send every
  question ever asked. The inbox already lists the questions, which is what
  "shown in the inbox only" needs.
- Retries: an attempt failing schedules the next at 1, 5 and 30 minutes
  (`RETRY_DELAYS_MS`); the fourth failure marks the row `failed`. So at most
  four attempts.
- `--notify-command` is a program path with no arguments, as the task
  says. The no-shell test names the script `notify;touch ab2530-pwned` and
  checks that it ran and that nothing was touched; with `sh -c` the test
  fails (checked by hand during the work).
- The inbox lists failed notifications of the last 7 days, at most 50, and
  only when there are some.
- Delivery is at least once: the attempt is recorded after delivery, so a
  crash in between delivers again after the restart.

## Ruled out

- Extra flags for command arguments (`--notify-arg`): not asked for; a
  wrapper script gives arguments.
- Delivering from a separate task outside the sweeper loop: the task names
  the existing loop, and `DRAIN_BATCH` (20) with the 10 s timeout bounds
  how long a drain can hold it.

## Verification

`cargo test -p autobahn-server` passes. `bash scripts/ci-web.sh` passes
with Node 26.15.0, web-dist matching the source. `.autobahn/pre-handoff`
reports nothing.

## Left to do

- AB-2531 calls `Service::queue_lead_alert` for the no-capable-client alert
  and shows alerts in the inbox; this work only queues and delivers them.
- Old `sent` and `unsent` rows are kept; nothing prunes the table yet.
