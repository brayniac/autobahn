---
status: shipped
opened: 2026-12-30
updated: 2026-12-30
task: AB-4042
branch: task/ab-4042
prs: []
---
# A supervisor whose token is refused says so, not that the server did not respond

## Goal

Found by the review of AB-3773
([2026-12-29-proxy-port-reuse-flake](2026-12-29-proxy-port-reuse-flake.md)).
When the server answers a job supervisor's `get_task` with 401 before the
push, `lease::Secure::run` (`crates/autobahn-client/src/lease.rs`) mapped it
to `Secured::NoResponse`, because `is_refusal` matches only a `ToolError`.
The supervisor then left the job in phase `finishing` with the warning "the
server did not respond before the push; the next recovery retries (... HTTP
401 ...)", and the `supervisor_gone` notice did not mention the 401. The
reader looked for a network fault when the token in client.toml was wrong,
expired or rotated. Retrying stays: the token can be corrected in
client.toml. Only the message changes.

Outcome: shipped. The warning and the notice name the 401 and client.toml;
the job is still left to the next recovery.

## What changed

- `lease::NoAnswer` (`crates/autobahn-client/src/lease.rs`) is what
  `Secured::NoResponse` now carries: the error text and `token_refused`,
  from `tracker::is_unauthorized`. `NoAnswer::before(what)` gives "the server
  did not respond before {what}" or "the server refused the token before
  {what} (HTTP 401); correct the token for this server in client.toml".
- `exit_no_response` (`crates/autobahn-client/src/supervisor.rs`) takes a
  `NoAnswer` and builds its warning from `before`, so every exit that leaves
  the job to the next recovery tells the two apart. Its callers that had an
  `anyhow::Error` pass it, so a 401 there is detected too.
- `Rel::NoResponse` (the release's result in `supervisor.rs`) carries
  `token_refused`, so the recovery paths that release and then exit say it
  too.
- `State::token_refused` (`crates/autobahn-client/src/jobfiles.rs`) keeps
  the warning of an owner that exited on a refused token, and is cleared
  when an owner exits through `exit_no_response` for another reason. The
  `supervisor_gone` notice (`crates/autobahn-client/src/notices.rs`) adds
  it. The notice read only `job.error` before, which an exit with no answer
  does not set.
- `a_connection_failure_gives_its_cause`
  (`crates/autobahn-client/src/gateway.rs`) held its port with a bound,
  non-listening socket on Linux instead of dropping a listener, so no other
  process can take the port before the call, as AB-3773 did for the test
  proxy.

Tests (`crates/autobahn-client/tests/supervisor.rs`):
`a_token_refused_before_the_push_is_named_with_client_toml` revokes the
job's token on the server after the worker starts, and checks that the
warning and the rendered `supervisor_gone` notice name the 401 and
client.toml, do not say "did not respond", and do not contain the token.
`an_unreachable_server_before_the_push_keeps_its_message` stops the test
proxy and checks the old warning and no mention of the token.

Verification on 2026-12-30, on a host at load average 170 to 220:
`.autobahn/pre-handoff` printed `pre-handoff: ok`.
`cargo test --locked -p autobahn-client --test supervisor before_the_push`
passed its 3 tests. `cargo test --locked -p autobahn-client --no-fail-fast`
failed 9 tests in three targets: `dispatch` (1), `sandbox_run` (1) and
`supervisor` (7). Rerun by name with `--test-threads=2` (or 1), 7 passed.
Two failed again, both on wall-clock assertions in code this change does
not touch: `gateway::a_failed_gateway_job_end_does_not_change_the_outcome`
(`tests/supervisor/gateway.rs:253`, the job's duration against 15 s) and
`exit_status_and_signals_pass_through` (`tests/sandbox_run.rs:579`, exit 143
for 9; the test sends SIGTERM 500 ms after the spawn, and that it came
before the shell's trap was set is an inference, not measured). Neither was
run on main on this host.

## Decisions

- One variant with a flag, not a new `Secured::TokenRefused`. The behaviour
  for both is the same (leave the job to the next recovery, or keep the
  release in the stage-1 hook), so every match arm would have repeated the
  `NoResponse` one. Reopen if a refused token should be handled differently,
  e.g. not retried.
- A field in `state.json` rather than setting `job.error`. `job.error` goes
  into the attempt and the job's result, and a later recovery that succeeds
  would have to clear it. The new field is read only by the
  `supervisor_gone` notice, which a finished job does not get.

## Ruled out

- Making `is_refusal` match a 401. It would turn a refused token into a lost
  lease (`Secured::Lost`), which sends the work to a side branch, instead of
  a retry that a corrected token lets finish. Reopen if the server ever
  answers 401 for a lease that is gone.

## Left to do

- `LeaseCheck::NoResponse` (`supervisor.rs`, the queue's lease check) still
  reads a 401 as no response; it only bails with "the lease check got no
  response". Not part of this task's message.
