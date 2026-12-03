---
status: open
opened: 2026-12-02
updated: 2026-12-02
task: AB-34
branch: task/ab-34-client
prs: []
---
# Design: inference endpoints, autobahn's client side

Status: open. The design is in `docs/inference-gateway.md` and waits for
the owner's review. No implementation task is filed.

## Goal

Say what autobahn needs from an OpenAI-compatible inference endpoint, and
the client and server work that follows: pointing workers at the endpoint,
tagging requests, recording the served model on attempts, handling an
endpoint that queues or rejects, worker timeouts, and stopping engines a
worker leaves behind.

## History

AB-34 first designed the whole gateway, including its engines and routing.
On 2026-12-02 the owner moved the gateway into a separate repository,
interchange, and kept only autobahn's side here. The earlier full design
went through six fresh-agent reviews, whose records are not in this
repository. Their findings that concern autobahn's side are carried into
this document:

- Nothing may be sent to a waiting caller before the endpoint commits to a
  response, so a 503 and a retry stay possible; the wait is capped under
  pi's 300 s HTTP idle timeout (A1 item 4).
- A long prefill would pass pi's idle timeout unless SSE comment pings are
  forwarded (A1 item 5).
- The leftover-process test cannot use `setsid sleep` or `nohup sleep`:
  `setsid(1)` is not on macOS, a `nohup` child is already killed by the
  group kill, and macOS returns no environment for platform binaries
  (AB-48 design, "Deviations in the implementation"). Task 1 uses a helper
  binary that calls `setsid()`, and the sweep lists all of the user's
  processes.
- The gateway token comes from a file, because `resolve_token` reads the
  MCP process's environment (`config.rs:285-296`).
- One pi model id has one `contextWindow` (pi `docs/compaction.md`, lines
  29-35), so a model offered at two context sizes is two model names (A2).
- pi's automatic retry covers "overloaded, rate limit, 5xx" (pi
  `docs/rpc-commands.md`, line 423).

## Review findings

A fresh-agent review of the first draft of this split returned "fix
first" (record not in this repository). Its fixes are in this change:

- pi 1.5.0 throws on a header whose variable is unset or whose command
  prints nothing (`dist/core/resolve-config-value.js`, line 72;
  `resolveHeadersOrThrow`), so both proposed header forms would have broken
  interactive pi. The headers now use a `!printf` command with a `:-interactive` fallback
  (a plain `${...:-...}` value is sent as literal text by pi).
- `is_billing_var` filters only variables copied from the client's
  environment (`dispatch.rs:294`), so task 2's mutation could not fail; it
  now removes the `.env()` call.
- A1 now allows a substitution only with `X-Autobahn-Allow-Hosted: 1`,
  which the pi provider does not set and the endpoint refuses for the
  dispatch token; adds lease renewal, `unsatisfiable` and the
  meaning of a 404; states that the 240 s is a cap and that the endpoint
  publishes its hold limit; and moves the `AUTOBAHN_WORKER` rule for
  engines into the contract as item 9.
- `inference_unavailable` named a source dispatch cannot see; A4 now names
  pi's records of the final error, and task 4 adds the column and a
  control.
- Task 1's in-job check could pass with the check disabled; the test worker
  now stays running.
- pi has no per-model `retry.provider.timeoutMs`; A5 says so.
- pi sets `responseModel` only when the response's `model` differs
  (`pi-ai/dist/api/openai-completions.js`, lines 346-347); A3 uses it.
- Citations: `kill_group` lines, the AB-48 design at 9c17925, sources not
  in this repository marked as such.

A1 also gained the job-end call (item 10), so an endpoint can free per-job
state when a job ends, and the published hold limit (item 4).

A second fresh-agent review returned "fix first" (record not in this
repository). Its fixes are in this change: pi does not expand variables in
`baseUrl` (`dist/core/provider-composer.js`, line 88), so it is a literal
URL that must match client.toml; task 5 now checks pi's handling of an SSE
`error` event and A1 item 7 defines it; the limits endpoint and lease
bodies are specified; the hosted opt-in is refused for the dispatch token;
the job-end criterion covers cancel and recovery; `responseModel` is
flagged only when it differs.

A third fresh-agent review returned "fix first". Its fixes are in this
change: preflight now checks pi's `baseUrl` against `[gateway].url`, which
the doc had claimed it did; tasks 1 and 4 both depend on AB-48; the lease is
renewed from when it is taken, including the wait before the worker starts;
that wait was first written as a new job state, `waiting` (replaced in the
fourth review, below); the
long-hold exception in A1 item 4 is defined by a list the endpoint publishes
(`long_hold_models`), which preflight checks against `needs_lease`; task 2's
pi test skips when `pi` is not installed; citation and wording fixes.

A fourth fresh-agent review returned "fix first". Its fixes are in this
change: the lease wait is an AB-48 supervisor phase, `leasing`, with
`job.state` left `running`, because AB-48 decided that `JobState` does not
change; the branch is rebased on e2588b0 and the `dispatch.rs` line numbers
re-derived there; A1 item 2 says the returned name includes the context
class; A1 item 7 gives the SSE `error` wire format; A5 now states, from the
pi and `openai` sources, that `retry.provider.timeoutMs` bounds only the
time to headers; preflight runs before the claim, finds `models.json` the
way the worker will, and honours a model-level `baseUrl`; a lease timeout
releases the task into its prior state; task 4's failure test uses a fake
worker; the sweep allowlist is configurable with more defaults.

A fifth fresh-agent review returned "fix first". Its fixes are in this
change: AB-48's `dispatch` returns for a job in `leasing`, which otherwise
its 360 s wait would cancel; leaving `leasing` runs AB-48's check for a
lost task lease, and SIGTERM, cancel and recovery handle the phase; A1 item
4 no longer says A5 sets a pi timeout, and its exception is for streaming
requests; task 3 stops and reports if `responseModel` is not in the
trajectory, since A1 has no query for the served model, and its test uses a
fake worker; gateway pi workers need a provider-qualified `{model}`; the
token-file check is before the claim; task 5's long test is `#[ignore]`d.

A sixth fresh-agent review returned "fix first". Its fixes are in this
change: the gateway lease is released when the worker's group is dead,
not at `done`, and a 404 on its `DELETE` is ignored; the stop path releases
the task before calling the endpoint; recovery finds the lease in a new
`state.json` field, `gateway_lease`, reads the gateway settings from its
own client.toml, and handles `stopping` with no worker; each new config key
has a named table, with the upgrade-order note `deny_unknown_fields`
requires; preflight checks the model is listed; A1's note on pings now says
forwarding llama-server's alone is not enough.

## Result so far

- The endpoint contract (A1): exact model identity with the served name in
  `X-Autobahn-Model` and the response `model` field; tagging headers; at
  most 240 s with nothing sent; SSE pings every 30 s; 400 on context
  overflow; optional leases.
- Worker configuration (A2), tagging and the training label (A3), dispatch
  preflight and leases (A4), timeouts (A5), the leftover-process sweep (A6).
- Workers already have `timeout_minutes` (`config.rs:123-124`), so A5 needs
  no new setting.

## Decisions

- autobahn depends only on the endpoint contract, so its tasks are tested
  against a stub endpoint and do not wait for interchange.
- The served model, not only the requested one, is recorded on the attempt,
  because training export reads `attempts.model` as the label (A3).
- Requests are tagged with headers (A3); per-job keys are ruled out below.

## Ruled out

- Per-job endpoint keys: minting and revocation for no gain while every
  caller is the owner's process. Reopen when callers the owner does not run
  use the endpoint.
- SSE keepalive comments while a caller waits for capacity, as the default
  for every request: they commit the response before a 503 is decided.
  Adopted only for a model in the endpoint's `long_hold_models` (A1 item 4). Reopen if
  other callers need waits longer than their idle timeout and accept an SSE
  error event as the only failure.
- AB-45 as a detector of worker engines: it checks autobahn's own test
  suite, not dispatched workers (A6). Reopen if AB-45 starts watching
  dispatched workers.
- A new per-model job timeout: workers already have `timeout_minutes`, and
  each pi model id is a separate worker. Reopen if one worker serves several
  pi model ids.

## Left to do

- Owner review of `docs/inference-gateway.md` and answers to its open
  questions.
- File the implementation tasks in its order after the review.
