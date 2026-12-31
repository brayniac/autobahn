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
  result: for a worker that failed on its own (`End::Failed` with an exit
  code, or stopped after a failing result by `stop_after_result`) with
  `trajectory_stdout` on and whose last result event reports an error, the
  text is appended as `worker exited with exit status: 1: <text>`, or after
  "the worker's result event reported an error (<subtype>, is_error
  <bool>)". The job error is what `job_status`, the notices and the
  handoff's "Worker did not finish cleanly" line show, so all three carry
  it.
- The text is also kept in `State::worker_error_text`
  (`crates/autobahn-client/src/jobfiles.rs`), and `job_entry` in
  `dispatch.rs`, which `credit_entry_of` (the supervisor's ledger write and
  gc) and the guard's read of job directories use, removes it from the
  error (`own_error`) before `says_too_low`. A first version read the whole
  error: a credit-backed job whose worker's `errors` array quoted "credit
  balance is too low" from a tool's output, and exited 1, marked the
  credit exhausted for the rest of its cycle (found in review of PR #338).
  A real credit error is still found by `credit::is_terminal_too_low` in
  the trajectory. A `state.json` without the field (an older client) is
  read as before: its error carries no worker text.

Tests: `a_failed_worker_error_has_its_result_error_text`,
`a_failed_worker_without_an_error_result_keeps_its_error`,
`a_worker_stopped_after_its_error_result_has_its_text`,
`a_worker_canceled_after_its_error_result_keeps_its_error`,
`an_antigravity_worker_error_result_text_is_not_added` and
`a_failed_job_whose_error_text_quotes_the_credit_error_leaves_the_credit`
in `crates/autobahn-client/tests/dispatch.rs`;
`a_stream_error_is_one_cut_line_of_an_error_result_only` in `dispatch.rs`.
Each of the last four fails with its guard removed (checked by mutation).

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
- Not for a timeout, a cancel or a signal: those errors say why the
  supervisor ended the worker, and the worker did not end on its own. A
  stop after a failing result does get the text: its error names only the
  subtype ("success, is_error true" for a model limit), which does not say
  why.
- The added text decides nothing, as `docs/design.md` says of the credit
  guard that text the job only read or quoted never counts. It is kept in
  a field of its own rather than found again in the error by its ": "
  separator, which the client's own error text can contain. Widening
  `credit::is_terminal_too_low` to the `errors` array was ruled out: such
  an entry can quote a tool's output.
- An error result with neither `result` nor `errors` (such as
  `error_max_turns`) adds nothing. Its subtype is already in the error of
  a stop after the result; for an exit it would be the only reason given.
  Reopen if such jobs are seen with the bare exit status.
- Not for an Antigravity worker (`FallbackKind::Antigravity`), whose stream
  text is never passed on, since it can quote the transcript.
- Unicode control characters (`char::is_control`, category Cc) are removed;
  format characters such as bidi overrides are kept. Reopen if a worker's
  error text is seen to misrender in a notice.
