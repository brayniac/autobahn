---
status: shipped
opened: 2026-12-03
updated: 2026-12-03
task: AB-84
branch: task/ab-84
prs: [35]
---
# pi's request timeout and SSE error handling against a stub endpoint

Status: shipped. Task 5 of `docs/inference-gateway.md`, measured against
pi 1.5.0. A5's reading of `retry.provider.timeoutMs` holds; A1 item 7 and
A4 gained the error form task 4 matches on.

## Goal

The endpoint contract (AB-34, [design entry](2026-12-02-inference-gateway.md))
rested on two readings of pi's source: that `retry.provider.timeoutMs`
bounds only the wait for response headers, so a long hold with comment
pings passes, and an unknown handling of an SSE `error` event inside a 200
stream. Measure both against the real pi and record the results in the
design.

## What was done

- `crates/autobahn-client/tests/pi_endpoint.rs`: a raw HTTP/1.1 stub that
  answers `POST /v1/chat/completions` with SSE headers and then a script
  per request (pings while holding, then content, an `error` event, or an
  HTTP status instead of a stream), and records when each request arrived
  and when pi closed it. Each test runs the `pi` on PATH with its own
  `PI_CODING_AGENT_DIR`, and skips with a printed reason without it.
- Two `#[ignore]`d full-scale tests (930 s pinged hold, 420 s silent hold)
  and six that run with the gates when pi is installed: the same pair
  scaled to 10 s timeouts, three SSE `error` cases and an HTTP 503. The
  rack-ci guest images have no node or pi (brayniac/infra
  `host-setup/guest-images`), so in CI these six take the skip path; only
  a local run with pi installed checks pi's behaviour.
- Results written into `docs/inference-gateway.md`: A5 "Measured", A1
  items 4 and 7, A4's final-error bullet, task 4's first step and test,
  and a result line under task 5.

## Results

All from local runs on 2026-12-03 with Homebrew `pi-coding-agent` 1.5.0;
the tables are in `docs/inference-gateway.md`, A5, "Measured".

- Pinged hold with pi defaults: a request pinged every 30 s for 930 s completed
  on its first attempt; pi exited 0 after 930.2 s with no retry.
- Silent hold with pi defaults: pi closed the request 301.4 s after it
  arrived (301.6 s in an earlier run) with `errorMessage: "terminated"` and retried.
- Scaled down (both timeouts 10 s): a 31 s pinged hold completes; a silent
  one is closed at 10.5 s. Mutation (pings removed from the pinged test):
  four requests each closed at 10.5 s, `finalError: "terminated"`, test red.
- SSE `error` event: pi keeps only `error.message`, as the assistant
  message's `errorMessage` with `stopReason: "error"`; `code` and `type` are
  dropped. It retries only when that text matches
  `RETRYABLE_PROVIDER_ERROR_PATTERN` (`pi-ai/dist/utils/retry.js`).
  Partial content before the event stays in the message.
- HTTP 503 with a JSON body: `errorMessage` is `503: ` plus the body's
  `error` object as JSON; retried three times on pi's own backoff (100,
  200, 400 ms with `baseDelayMs` 100), not the 1 s `Retry-After`.
- The session JSONL (the trajectory dispatch uploads) holds one assistant
  error message per attempt and no `auto_retry_*` events; those go to
  stdout in `--mode json` only. Text mode exits 1 after a final provider
  error; `--mode json` exits 0.

## Verification

- `cargo test -p autobahn-client --test pi_endpoint` with pi 1.5.0 on
  PATH: 6 passed, 2 ignored, about 32 s. Without pi on PATH the six print
  a skip reason and pass.
- `cargo test -p autobahn-client --test pi_endpoint -- --ignored
  --nocapture`: the two full-scale tests, about 15.5 min, run by the
  worker; their numbers are in "Results".
- Mutation: `ping_every` set to `None` in
  `pi_waits_through_a_pinged_hold_scaled_down` fails the test (four
  requests, each closed about 10.5 s after arrival); re-run in review of
  PR #35.

## Decisions

- The endpoint starts every SSE `error` event's `message` with
  `inference_unavailable: ` (A1 item 7), and task 4 matches that prefix or
  `503: ` on the last assistant message's `errorMessage` (A4). Reason: the
  event's `code` and `type` never reach the trajectory, so without a fixed
  prefix an endpoint error cannot be told from any other provider error.
  `an_sse_error_is_recorded_by_its_message_and_not_retried` shows the
  prefix alone does not make pi retry. Reopen if pi starts recording the
  error's `code` or `type`.
- Which endpoint errors pi should retry is left to the endpoint; A1 item 7
  names the two patterns in pi that decide it. Reason: it depends
  on the gateway's hold and retry policy in interchange, not on autobahn.
- A raw TCP stub instead of axum: the test needs exact control of when
  each byte is sent and to see the client close, and it adds no dependency.
- The scaled-down tests set `retry.provider.timeoutMs` explicitly, so they
  do not depend on it defaulting to `httpIdleTimeoutMs`; the full-scale
  tests use pi's defaults, which is what workers run with.
- The endpoint's 503 carries the JSON body `{"error": {...}}` (A1 item 4).
  Reason: pi records a 503 as `503: ` plus the body's `error` object only
  when that object is present; an empty or plain-text body gives `503 `
  and other text (`formatProviderError` in `pi-ai/dist/utils/error-body.js`),
  which task 4's match would miss. Found in review of PR #35.
- `run_pi` removes `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY` and their
  lowercase forms. Reason: pi's HTTP client reads them (undici's
  `EnvHttpProxyAgent` the first two, pi-ai's `node-http-proxy.js` also
  `ALL_PROXY`), so a proxy in the test's environment sent pi's requests to
  the proxy instead of the stub. Found in review of PR #35.

## Ruled out

- Bumping pi's `httpIdleTimeoutMs` or `retry.provider.timeoutMs` for
  long-hold workers: the measurement shows neither binds once headers and
  pings flow. Reopen if a later pi version fails
  `pi_waits_through_a_pinged_hold_scaled_down`.

## Left to do

- Task 4 (AB-83) implements the `inference_unavailable` match on the form
  recorded in A4.
- The gateway (interchange) has to adopt the `inference_unavailable: `
  prefix from A1 item 7 and the 503 JSON body from A1 item 4.
- For the 503, `an_http_503_is_retried_and_recorded_with_its_status`
  asserts pi's own delays (100, 200, 400 ms), not `Retry-After`. From the
  source (not measured), pi reads `Retry-After` only for `retry.provider`
  retries, which default to 0 (`pi-ai/dist/utils/provider-retry.js`).
