---
status: shipped
opened: 2026-12-29
updated: 2026-12-29
task: AB-3773
branch: task/ab-3773
prs: []
commits: [b820697, 4637067, 2e91a84]
---
# `release_resumption_uses_a_token_rotated_after_start`: a stopped test proxy frees its port, and a foreign server answers 401

## Goal

`release_resumption_uses_a_token_rotated_after_start`
(`crates/autobahn-client/tests/supervisor.rs`) failed once on 2026-12-28, in
run 14 of an AB-3651 20x sweep of
`cargo test --locked -q -p autobahn-client --test supervisor` under load
average 12-42. Its setup helper `keep_a_release` asserted
`err.contains("unreachable for")` on the job's error and instead got an HTTP
401 from `get_task`. That the freed port caused it is an inference from the
matching signature (the foreign listener was not recorded); the positive
control below reproduces the signature. Name the mechanism with evidence and
deflake.

Outcome: reproduced by a positive control. The test's `proxy::Proxy`
(`crates/autobahn-client/tests/support/proxy.rs`) released its ephemeral port
while stopped; a concurrent test's server can bind that port and answer the
supervisor's retried call with a 401 for the unknown token. On Linux the
proxy now holds its port with a bound, non-listening socket while stopped,
so connections are still refused and no ephemeral bind can take the port.

## Mechanism

1. `keep_a_release` dispatches a gated job through a `proxy::Proxy` bound to
   `127.0.0.1:0`, then calls `proxy.stop()`, which closed the listener and
   freed the ephemeral port for the whole stopped window (seconds).
2. Every supervisor-suite test binds listeners to `127.0.0.1:0`
   (`ServerThread::start` at `crates/autobahn-client/tests/supervisor.rs:76`,
   `Proxy::start`). The 20x sweep runs 20 test processes, each running tests
   in parallel, so ephemeral binds are frequent, and one can receive the
   freed port.
3. The supervisor's release path secures the lease (`lease::Secure::run`,
   `crates/autobahn-client/src/lease.rs:465`), whose `get_task` reconnects
   the MCP client. The initialize request reaches the foreign server and is
   answered `HTTP 401 Unauthorized` (its database knows no token of ours).
4. The tracker's per-try classification (`classify`,
   `crates/autobahn-client/src/tracker.rs:316`) resolves the 401 to
   `Failure::Refused`, so the call is not retried and never becomes the
   `Unreachable` error whose Display says "unreachable for"
   (`crates/autobahn-client/src/tracker.rs:206`).
5. `is_refusal` (`crates/autobahn-client/src/tracker.rs:80`) is narrower than
   `classify`: it matches only a `ToolError` (the server's answer to a sent
   tool call), not a refused initialize. So `lease.rs`'s `get()` maps the
   error to `Secured::NoResponse`. With the `stage1_keep_release` test hook,
   which this helper sets, `keep_release_as_stage1`
   (`crates/autobahn-client/src/supervisor.rs`) writes
   `release.pending.json` with the job error set to the 401 text. Without
   the hook the supervisor exits in `finishing` and a recovery retries. The
   text:

   ```
   autobahn get_task call failed: could not connect to autobahn at
   http://127.0.0.1:37511/mcp: ... unexpected server response: HTTP 401
   Unauthorized: {"error":"unauthorized"}, when send initialize request; the
   release into review and its handoff are kept in .../release.pending.json,
   and sent by a running client, or when a client next starts
   ```

   The release is kept (the second assert on `release.pending.json` would
   pass), but the first assert, on "unreachable for", fails. This matches
   the reported failure exactly.

The test's own token rotation was ruled out: `rotated_after_start` builds its
stale-token dispatcher only after `job_with_a_kept_release` returns, and the
failure was inside that helper.

## Reproduction (positive control)

A temporary test (not committed; run at the fix's parent commit) copied
`keep_a_release` and, right after `proxy.stop()`, bound a second
`autobahn_server::api::router` over its own database on the proxy's exact
freed port (a `tokio::net::TcpSocket` with `SO_REUSEADDR`). The job then
ended with the error quoted above — the 401 from `get_task`, the kept
release, and no "unreachable for" — on every run
(`cargo test -q -p autobahn-client --test supervisor ab3773_positive_control`).

## What shipped

- `crates/autobahn-client/tests/support/proxy.rs`: on Linux, `stop()` now
  binds a `TcpSocket` to the proxy's address with `SO_REUSEADDR` and without
  `listen()`, and `restart()` listens on that same socket. A connection to a
  bound, non-listening port is refused (RST) there, as before, and the port
  stays owned, so no ephemeral bind can take it. On other systems `stop()`
  leaves the port free, as before.
- `crates/autobahn-client/tests/supervisor.rs`: regression test
  `a_stopped_proxy_refuses_connections_and_holds_its_port` (connect refused
  while stopped; a bind without `SO_REUSEADDR` gets `AddrInUse`; restart
  listens again).

## Decisions

- Hold the port with `SO_REUSEADDR` on the holder. Without it, the holder's
  own bind can fail for up to 60 s against TIME_WAIT pairs the proxy's
  closed connections leave on its address. With it, Linux still keeps the
  port out of ephemeral (`bind("127.0.0.1:0")`) allocation — the only way a
  foreign test acquires a port — measured directly: with 2,000 ports held by
  bound, non-listening `SO_REUSEADDR` sockets, 50,000 ephemeral
  `SO_REUSEADDR` binds hit a held port 0 times (expected ~3,500 if the
  allocator could share; Linux 7.2.12). An *explicit* bind with
  `SO_REUSEADDR` can still share a bound, non-listening port on Linux, but
  no test binds another test's address on purpose.
- Fix the proxy, not the one test: every test using `behind_proxy` (the
  kept-release and renewal families) and `tests/retry.rs`, which uses the
  same proxy, had the same window; this one was just the one the sweep
  caught.
- Hold the port on Linux only. On macOS a SYN to a bound, non-listening
  socket is dropped, not refused (xnu `bsd/netinet/tcp_input.c`: a segment
  matching a socket in TCPS_CLOSED takes `goto drop`), so each connection
  would wait for the 10 s connect timeout and tests that pass there today
  would fail. There `stop()` leaves the port free and the original, rare
  flake stays possible.
- `restart()` calls `listen()` on the held socket instead of dropping it and
  binding again, so no other process can take the port in between.

## Ruled out

- A race between the test's token rotation and its setup reads: the rotation
  happens only after the failing helper returns (see Mechanism). Reopen if
  the test ever fails after `rotated_after_start` with a 401 whose token is
  `not-a-token`.
- Holding the port on macOS this way (see Decisions): reopen if a way to
  get a refusal from a held port there is found.
- Treating the 401 differently in `lease.rs` (for example `Secured::Lost` on
  a refused initialize): a genuine 401 means the job's token was rotated,
  and keeping the release for `resume_pending_releases`, which re-reads the
  token from client.toml, is exactly what this test verifies. Product
  behavior unchanged. Reopen if a kept release loops forever on a 401 in
  production. The product's misleading message on a 401 is a separate task.
- Holding the port without `SO_REUSEADDR` (airtight even against explicit
  reuseaddr binds): fails to bind against TIME_WAIT for up to 60 s, which
  would make `stop()` unreliable. Reopen only with a way to avoid TIME_WAIT
  on the proxy's side (for example `SO_LINGER(0)` on accepted sockets) if
  explicit-bind sharing is ever observed in practice.

## Verification

At commit `b820697` on the 32-CPU Linux 7.2.12 machine, while other jobs ran:

- Positive control before the fix: the 401 failure signature on every run
  (above).
- `cargo test --locked -q -p autobahn-client --test supervisor
  a_stopped_proxy_refuses_connections_and_holds_its_port`: pass.
- `cargo test --locked -q -p autobahn-client --test supervisor` alone:
  282 passed, 0 failed, 1 ignored, 107 s.
- 20 suite runs as two concurrent loops of 10, load average 35-90:
  `release_resumption_uses_a_token_rotated_after_start` and the whole
  `behind_proxy` family passed 20/20. The only failures were the
  leftover-scan family (AB-3757): the two suites share this job's
  `CARGO_TARGET_DIR`, so each scan matched the sibling suite's supervisor
  processes by their identical exe path, in every run.
- 20 sequential suite runs (the original AB-3651 sweep's shape), load
  average 70-214 against the original 12-42: the target test and the proxy
  family again passed 20/20; 6 of 20 runs fully green. The failures were
  the leftover-scan family again — in run 5 the reported `left` pids ran
  another workspace's supervisor binary, AB-3757's
  foreign-process counting exactly — plus five singleton timing flakes at
  that load (`a_live_supervisor_reclaims_at_its_next_renewal` twice, missed
  its reclaim window by 1.5 s;
  `a_recovery_dead_after_its_release_is_found_released`;
  `a_supervisor_stuck_in_finishing_is_killed_at_its_limit` at load 214;
  `gateway::a_failed_gateway_job_end_does_not_change_the_outcome`), none in
  the proxy family and none touching the changed code.
- `cargo fmt --all -- --check`, `cargo clippy --locked --workspace
  --all-targets -- -D warnings`, `.autobahn/pre-handoff`: pass.

At `b6d5100`, the final code: `--test retry` 10 passed; the 18 proxy tests
passed twice. A full supervisor run at 2e91a84 had 7 failures under load, none
in a test that uses the proxy; each passed three times when run alone.

## Left to do

- None for AB-3773. The leftover-scan family's foreign-process counting
  under concurrent suites is AB-3757 (related, not the same). Reopen if the
  test fails with a 401 again: that would mean a listener acquired a held
  port, so record the listener's pid and exe from the sweep report.
