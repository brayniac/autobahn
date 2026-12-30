---
status: shipped
opened: 2026-12-30
updated: 2026-12-30
task: AB-4295
branch: task/ab-4295
prs: []
---
# A failed worker's job error carries its result event's error text

## Goal

A Claude Code worker that ends on the account's model limit exits 1 with an
empty `worker.log`. The job error was only
`worker exited with exit status: 1` (`worker_exited` in
`crates/autobahn-client/src/supervisor.rs`); the reason ("You've hit your
<model> limit · resets <time>") was only in the final result event of
`trajectory/stdout.jsonl`. The task records at least 19 such jobs on
2026-12-29, one first put down to a full disk.

## What shipped

- `stream_error` in `crates/autobahn-client/src/dispatch.rs`: from the last
  `{"type":"result"}` line of the stream (the same bounded tail read as
  `stream_result`, now shared as `last_stream_result`), when it reports an
  error (`is_error` true, or a `subtype` starting with `error`), its `result`
  text, else its `errors` strings joined with "; ". The text is the worker's
  data: each run of whitespace or control characters becomes one space, and
  it is cut to 300 characters with "…".
- `with_stream_error` in `supervisor.rs`, applied to the worker loop's
  result: for a worker that exited on its own (`End::Failed` with an exit
  code) with `trajectory_stdout` on, the text is appended as
  `worker exited with exit status: 1: <text>`. The job error is what
  `job_status`, the notices and the handoff's "Worker did not finish
  cleanly" line show, so all three carry it.

Tests: `a_failed_worker_error_has_its_result_error_text` and
`a_failed_worker_without_an_error_result_keeps_its_error` in
`crates/autobahn-client/tests/dispatch.rs`;
`a_stream_error_is_one_cut_line_of_an_error_result_only` in `dispatch.rs`.

Verification on 2026-12-30, on a host at load average about 240:
`.autobahn/pre-handoff` printed `pre-handoff: ok`. In
`cargo test --locked -p autobahn-client --no-fail-fast` every test passed,
but the `dispatch` target's test-hygiene check reported a leaked temp dir. A
rerun of that target left nothing behind but failed
`an_idle_worker_is_stopped_with_sigterm_and_its_work_committed` on a deadline
assertion, and that test passed when rerun by name. Neither failure touches
this change's paths.

## Decisions

- Only an error result counts. A non-error result followed by exit 1 adds
  nothing: its text is the worker's answer, not a reason, and the handoff
  already quotes it.
- Not for a timeout, a cancel, a signal or a stop after the result: those
  errors already say why, and only a worker's own failing exit is the case
  the task names.
- Not for an Antigravity worker (`FallbackKind::Antigravity`), whose stream
  text is never passed on, since it can quote the transcript.
- Unicode control characters (`char::is_control`, category Cc) are removed;
  format characters such as bidi overrides are kept. Reopen if a worker's
  error text is seen to misrender in a notice.
