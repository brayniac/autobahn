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

Outcome: shipped. The warning and the notice name the 401, the worker or
role, and where in client.toml its token is corrected; the job is still
left to the next recovery.

## What changed

- `lease::NoAnswer` (`crates/autobahn-client/src/lease.rs`) is what
  `Secured::NoResponse` now carries: the error text and `token_refused`,
  from `tracker::is_unauthorized`. `NoAnswer::before(what, advice)` gives
  "the server did not respond before {what}" or "the server refused the
  token before {what} (HTTP 401); {advice}". It has no conversion from a
  string, so a caller cannot drop the flag by passing text.
- `Sup::token_advice` (`crates/autobahn-client/src/supervisor.rs`) is the
  advice. A worker job with `token_env` in the spec's `worker_config`:
  "correct the variable <NAME> that client.toml names for worker <name>, and
  restart the client"; with an inline `token`: "correct the token
  client.toml gives worker <name>"; a role job: "correct the variable that
  [roles.<role>].token_env names in client.toml, and restart the client",
  since its supervisor token is minted again on a 401 and a 401 left means
  the role's token is refused. It names a variable, never a value.
- `exit_no_response` takes a `NoAnswer` and builds its warning from
  `before`. Its callers that had an `anyhow::Error` pass it, so a 401 there
  is detected too. `side_handoff` returns a `NoAnswer` as its error, so a
  401 at the side-branch handoff (the side path, the stop path and recovery
  from `stopping`) keeps the flag.
- Recovery's `whoami` (`exit_whoami`) words a 401 "the server refused the
  token for whoami (HTTP 401); {advice}; the next recovery retries", and
  replaces an earlier whoami warning of either wording, so repeated
  recoveries leave one. The log line of a `whoami` that is asked again after
  the worker is watched tells the two apart too.
- A 401 on `release_task` itself reads "released nothing: the server refused
  the token for the release", and the inner text of a release that
  `lease::Secure` stopped no longer carries the advice, so the stop path's
  warning gives it once. The kept-release completion's release and handoff
  (`complete_pending_release`) and the log lines of a lease renewal or
  re-securing that got a 401 say so too.
- `Rel::NoResponse` (the release's result in `supervisor.rs`) carries
  `token_refused`, so the recovery paths that release and then exit say it
  too.
- `State::token_refused` (`crates/autobahn-client/src/jobfiles.rs`) keeps
  the warning's sentence, without the error (which can carry the server's
  URL or a proxy's 401 body), of an owner that exited on a refused token.
  `exit_no_response` and `exit_whoami` set or clear it, and every recovery
  clears it when it starts, so a recovery that dies, or stops for another
  reason, does not leave stale advice. The `supervisor_gone` notice
  (`crates/autobahn-client/src/notices.rs`) adds it. The notice read only
  `job.error` before, which an exit with no answer does not set.
- `docs/design.md`: S2 step 5, the side-branch handoff and the notices
  reader name the 401 wording and the field.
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
`a_refused_inline_token_is_named_as_client_tomls_token` checks the advice for an
inline token. `a_token_refused_for_whoami_is_named_once_and_cleared_after` kills
the supervisor, lets the worker finish, revokes the token, runs recovery twice
(one whoami warning, `token_refused` and the notice name the variable), then
once with the server unreachable (`token_refused` cleared, the notice no longer
blames the token). `a_token_refused_at_the_side_handoff_is_named` revokes the
token at the `before_side_handoff` pause.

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

- `LeaseCheck::NoResponse` (`supervisor.rs`, `lease_check_task`, used by the
  kept-release completion `complete_pending_release`) still reads a 401 as
  no response and bails with "the lease check got no response; kept". The
  queue's own lease check drops the error of a 401 and keeps waiting. Both
  are left to a separate task the lead files; neither goes through
  `exit_no_response`, so neither adds the warning this task changes.
