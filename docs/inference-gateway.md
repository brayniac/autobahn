# Inference endpoints: autobahn's client side

Status: design (AB-34). Nothing here is implemented. The tasks in the
last section are filed as AB-80 to AB-84.

This document covers what autobahn-client and autobahn-server need from an
OpenAI-compatible inference endpoint, and the client work that follows. The
gateway that serves the endpoint, its routing and its engines are designed
in a separate repository, interchange. Nothing here depends on how
interchange works inside; it depends only on the endpoint contract in A1.

Citations of autobahn code name the function, type or constant, and are
to main at ee5b0f3, which includes AB-48's job supervisors (#7, f0bd421). The
first version of this document cited line numbers from before AB-48. pi
citations are to pi 1.5.0.

## Problem

Agents start inference servers themselves, and nothing tracks or stops them.
Two were seen on 2026-12-02 (recorded in AB-34 in the autobahn tracker;
not in this repository):

- pi-local's own llama-server, started by hand from an interactive session
  with `nohup` on 2026-11-28, which does not survive a reboot.
- A small-model llama-server started by a dispatched worker (job
  6b104eb5-35132-0). It was still running after the worker exited, with
  ppid 1, and someone killed it by hand.

A job's supervisor kills the worker's process group when the job ends. Each
job has a detached supervisor process (`autobahn-client run-job <id>`, module
`supervisor.rs`) that is not a descendant of the MCP process, so the kill no
longer depends on the MCP process staying up. `start_stage` spawns a start gate
(`autobahn-client exec-worker -- <program>`) with `process_group(0)`, which
execs the worker, and records its pid, the worker's pid and group id, as
`gate.pgid`.
`dispatch::kill_group` sends SIGKILL to that group with `killpg` and then
reaps the worker. It is called when the worker exits, when the timeout
passes and when `cancel_requested` is seen (all in `worker_stage`), and for
SIGTERM, SIGINT and SIGHUP in `stop` (stage `Stage::Worker`).

If the supervisor dies, the next autobahn-client that reads the job's state,
or that starts up, finds the owner dead and starts `run-job <id> --recover`
(`recover_main`). Step 2 there calls `procs::kill_worker_group`,
which kills members of the worker's group (found by group id, via
`group_members`) that are the worker itself (pid and start time) or whose
environment has `AUTOBAHN_WORKER=<job id>`, in at most `KILL_ROUNDS` rounds
(`kill_group_matching`). Before that, `kill_owner_group` kills members of the
dead supervisor's own group whose environment has
`AUTOBAHN_SUPERVISOR=<job id>`. Both enumerate one process group, not the
user's processes.

A process that leaves the group with `setsid` or `setpgid` is therefore not
killed by `kill_group`, and not by recovery either (`docs/design.md`,
"Dispatch", "Shared repository state", "Each worker runs as its own
process group", and "Job supervisors", "3. Cancelling and signals",
"Killing the group"). Before AB-48 the kill ran only in the
MCP process's `supervise` task, so an exit of that process left the group
alive (`docs/design.md`, "Job supervisors", "Current behaviour"); that
route is closed on main. The small-model server was seen before AB-48 and
outlived its job by one of three routes: it left the group, it was started
outside it, or the owning MCP process exited before the job ended. The
first two still apply. Which one it was is not known.

Workers also need a model endpoint that is not a single process on one
machine, and attempts need a label that says which model produced them.

## Scope

- Workers that can use an OpenAI-compatible endpoint: pi and other
  local-model workers (`billing = "local"`), API-billed workers, and
  workers that need a model as a tool.
- Claude Code on a subscription is out of scope. Pointing it at a gateway
  switches it to API billing, and dispatch drops every `*_BASE_URL`,
  `*_API_KEY`, `*_AUTH_TOKEN` and `ANTHROPIC_*` variable from non-API
  workers (`is_billing_var` in `crates/autobahn-client/src/config.rs`,
  applied in `Dispatcher::worker_env` in `dispatch.rs`).
- The endpoint does not go inside autobahn-server, which stores state only
  and holds no vendor credentials.

## Recommendation

1. Define the endpoint contract autobahn relies on (A1): exact model
   identity, the tagging headers, a bounded silent wait, pings during long
   responses, and optional leases.
2. Point workers at an endpoint through client.toml and two environment
   variables that dispatch sets (A2).
3. Tag every request with the job and task, add `job_id` to attempts, and
   record the served model on the attempt as the training label (A3).
4. Have dispatch check the endpoint before starting a worker, take a lease
   for models that need one, and record inference failures as their own
   failure reason (A4).
5. Keep pi's timeouts at their defaults: once response headers arrive,
   its request timeout no longer applies, measured against pi 1.5.0 in
   task 5 (A5).
6. Sweep for a worker's leftover processes after each job, and tell workers
   not to start inference servers (A6).

## A1. The endpoint contract

What autobahn assumes of the endpoint a worker is pointed at:

1. OpenAI-compatible `POST /v1/chat/completions` (streaming and not) and
   `GET /v1/models`, with bearer-token authentication.
2. The request's `model` names exactly what serves it. The endpoint never
   answers a request with a different model or quant than the one named,
   including on retries and fallbacks, unless the request carries
   `X-Autobahn-Allow-Hosted: 1` and the caller's token permits it. The pi
   provider dispatched workers use does not set that header, and the
   endpoint refuses it for the token in `[gateway].token_file` (A2), which
   the endpoint issues for dispatch. Each response carries
   `X-Autobahn-Model`, and the OpenAI `model` field in the response body
   carries the same value. Both equal the request's `model`, context class
   included (a request for `<model>-256k` gets `<model>-256k` back), unless a
   substitution was allowed, in which case both name the model that served
   it, so the caller sees the substitution (A3).
3. It accepts and records the request headers `X-Autobahn-Job`,
   `X-Autobahn-Task` and `X-Autobahn-Caller` (A3).
4. Waiting. It sends nothing for at most 240 s while a request waits for
   capacity, then either starts the response or answers 503 with
   `Retry-After` and the JSON body `{"error": {"code": 503, "message":
   "inference_unavailable: <reason>", "type": "<text>"}}`. With that body
   pi records `503: ` followed by the `error` object as JSON. With an
   empty body, a plain-text body or `{"error": "<string>"}` it records
   `503 ` followed by other text, which A4's match does not catch
   (`formatProviderError` in `pi-ai/dist/utils/error-body.js`; checked by
   hand against pi 1.5.0). pi retries this 503, because the `503` at the
   start of the message matches its retry pattern. It does not retry it
   when the message matches `NON_RETRYABLE_PROVIDER_LIMIT_ERROR_PATTERN`
   or counts as a context overflow (A1 item 7). The endpoint's
   default wait may be lower; a caller may set `X-Autobahn-Max-Wait:
   <seconds>` up to 240. The one exception: a streaming request for a
   model the endpoint designates long-hold may get response headers
   early, followed by an SSE comment line at least every 30 s while it
   waits, and an SSE `error` event when the endpoint's hold limit
   passes. `GET /gateway/v1/limits` returns `{"long_hold_s": <seconds>,
   "long_hold_models": ["<name>", ...]}`. The worker config must mark each
   listed model `needs_lease` (A4). In the text mode dispatch uses (A4),
   nothing reaches `worker.log` or the session JSONL from when pi sends a
   request until the response ends: pi appends the assistant message to
   the session JSONL at `message_end` (`dist/core/agent-session.js`), and
   writes to stdout and stderr only when the run ends
   (`dist/modes/print-mode.js`; the README's pi worker command passes
   `--no-extensions`). So a model's `long_hold_s` plus its longest
   response time stays under the `idle_timeout_minutes` of every worker
   that uses it (A5). pi's timeouts need no change for the hold: with pi
   1.5.0's defaults a request held 930 s this way completes on its first
   attempt (A5, "Measured").
5. A streaming response that has started sends an SSE comment line at least
   every 30 s while no data is flowing, for example during a long prefill.
6. A request whose prompt the serving engine cannot hold gets a 400
   (llama-server's `exceed_context_size_error`, or the same shape). The
   endpoint may accept a prompt longer than the model's nominal context
   when the serving engine can hold it; pi compacts at its own
   `contextWindow` (A2), so it does not rely on the 400.
7. A started stream may end with an SSE `error` event naming the reason,
   for example an engine that stopped mid-response. On the wire it is
   llama-server's own form for an OpenAI-compatible stream, a `data:` line
   whose JSON is `{"error": {"code": <int>, "message": "<text>", "type":
   "<text>"}}` (`format_error` and `format_oai_sse` in llama.cpp
   `tools/server`). The caller treats it as a failed request.

   pi 1.5.0 keeps only the `message` text. It becomes the assistant
   message's `errorMessage`, and `code` and `type` are dropped (A5,
   "Measured").

   The endpoint starts the `message` of every `error` event it sends, its
   own or one forwarded from an engine, with `inference_unavailable: `.
   Dispatch matches on that prefix (A4). A forwarded engine error is
   therefore recorded as `inference_unavailable`.

   pi retries the request, up to `retry.maxRetries` times, when the text
   matches `RETRYABLE_PROVIDER_ERROR_PATTERN` and does not match
   `NON_RETRYABLE_PROVIDER_LIMIT_ERROR_PATTERN` (both in
   `pi-ai/dist/utils/retry.js`). Before either, `_isRetryableError`
   (`dist/core/agent-session.js`) checks `isContextOverflow`
   (`pi-ai/dist/utils/overflow.js`), and pi does not retry a message that
   matches one of its `OVERFLOW_PATTERNS`, such as "too many tokens",
   "token limit exceeded" or "exceeds the available context size", and
   none of its `NON_OVERFLOW_PATTERNS`, such as "rate limit"; it leaves
   that error to compaction. The prefix matches none of these patterns,
   so the rest of the text decides. Which SSE errors pi should retry is
   the endpoint's choice, and the endpoint checks each message it sends
   against these patterns.
8. Leases: `POST /gateway/v1/leases` with body `{"model": "<name>",
   "ttl_s": <seconds>}` and the job's `X-Autobahn-Job` header asks the
   endpoint to have capacity for that job and returns `{"id": "<lease id>",
   "state": "pending" | "serving" | "unsatisfiable"}`;
   `POST /gateway/v1/leases/{id}/renew` extends it by `ttl_s` and returns
   the same body; `GET /gateway/v1/leases/{id}` returns the same body;
   `DELETE` releases it. A 404 on `POST /gateway/v1/leases`
   means the endpoint has no leases, and dispatch treats every model as
   available. A 404 on `GET` or renew of an id means the lease was lost,
   and dispatch takes a new one (A4).
9. An endpoint that starts engine processes removes `AUTOBAHN_WORKER` from
   their environment, so the post-job sweep (A6) does not take an engine
   started during a job for the job's own.
10. Job end: dispatch sends `DELETE /gateway/v1/jobs/{job_id}` when a job
    whose worker started ends, whatever the outcome, so the endpoint can
    free anything it holds for the job. A job whose worker never started
    sends nothing, because it made no request; task 4 (AB-83) extends the
    call to a job that ends in `leasing` (A4). There are two exceptions. A
    supervisor lost between recording the worker's process and starting the
    worker leaves a job whose recovery sends the call. A lost role job that
    is canceled while no client has a token for its role ends without it. A
    404 is ignored. The job's supervisor sends it, with the `[gateway]`
    token, after the job-end sweep (A6) and after it writes `finishing`
    (or, on the stop path, after it releases the task), and the recovery of
    a lost supervisor sends it if the supervisor had not. A process the
    sweep leaves running can still send a request, and the endpoint then
    holds a slot for the job until it frees it by itself. `job_id` is the
    value of `X-Autobahn-Job`. The call is tried up to 3 times, 3 s each,
    and follows no redirect; a failure is added to the job's warnings and
    does not change its outcome (`crates/autobahn-client/src/gateway.rs`,
    AB-2347).

Items 4 and 5 follow from pi's HTTP idle timeout, `httpIdleTimeoutMs`,
300,000 ms by default, which covers headers and body ("HTTP header and body
idle timeout", pi 1.5.0 `docs/settings.md`, line 126). llama-server
sends SSE comment pings during a streaming response
(`--sse-ping-interval`, default 30, `llama-server --help`), but only after
more than 30 s of silence, so forwarding them alone misses "at least every
30 s" by a little; an endpoint in front of it adds its own ping sooner
(interchange sends one after 25 s).

## A2. Pointing workers at the endpoint

- client.toml gets a `[gateway]` table with `url`, `token_file` (a path,
  read when a job starts), `lease_wait_s` and `lease_ttl_s`, and per-worker
  keys `gateway = true` and `needs_lease = true`. The sweep allowlist and
  the extra known-engine names (A6) go in a `[sweep]` table. The training
  label mapping (task 3) is server configuration, because training export
  runs on the server. `Config` and `WorkerConfig` reject unknown fields
  (`#[serde(deny_unknown_fields)]` on both in `config.rs`), so an older autobahn-client refuses a
  client.toml that has any of these; every running client must be upgraded
  before they are added, and the README says so, as AB-48 does for
  `max_jobs`. For such a
  worker, dispatch sets `AUTOBAHN_GATEWAY_URL` and `AUTOBAHN_GATEWAY_TOKEN`
  in the worker's environment after the allowlist, the way it sets
  `AUTOBAHN_WORKER` (`dispatch` in `crates/autobahn-client/src/dispatch.rs`
  pushes `WORKER_ENV` onto the worker environment after `worker_env`).
- A file is used because both other routes read the dispatching MCP
  process's own environment: a name in the worker's `env`
  (`Dispatcher::worker_env`) and a `token_env`-style setting
  (`WorkerConfig::resolve_token` in `config.rs`). Either would require the token in every session that
  runs autobahn-client.
- Variables that `dispatch` appends to the worker environment after
  `Dispatcher::worker_env` are not filtered by
  `is_billing_var` (`crates/autobahn-client/src/config.rs`), which
  applies only to variables copied from the client's own environment in
  `Dispatcher::worker_env`. The names still avoid billing patterns,
  because ad-hoc tools read the same names from the person's shell and a
  non-API worker's `env` list refuses a billing variable
  (`WorkerConfig::check` in `config.rs`, which also refuses `--bare`).
- Dispatch also sets `AUTOBAHN_TASK` to the task ref, for the tagging
  headers (A3).
- pi reads the endpoint through a provider in `~/.pi/agent/models.json` with
  `"apiKey": "${AUTOBAHN_GATEWAY_TOKEN}"` and the tagging headers. pi
  interpolates `$NAME` or `${NAME}` from the environment in `apiKey` and
  header values (pi 1.5.0 `docs/models.md`, line 65), but not in `baseUrl`,
  which it copies unchanged (`dist/core/provider-composer.js`, lines 88 and
  139). `baseUrl` is therefore the endpoint's literal URL plus `/v1`, and
  must match client.toml's `[gateway].url`; dispatch's preflight checks it
  (A4). `AUTOBAHN_GATEWAY_URL` is for the worker prompt and other
  tools. Provider-level
  `headers` in `models.json` "resolve like apiKey" (pi
  `docs/models-configuration.md`, line 20); not yet tested with pi 1.5.0.
- One pi model id has one `contextWindow`, and pi compacts when context
  passes `contextWindow - reserveTokens` (16384 by default; pi
  `docs/compaction.md`, lines 29-35). A model offered at two context sizes
  is therefore two pi model ids, each with its own `contextWindow`, and the
  endpoint must treat them as two model names (A1 item 2).
- Ad-hoc agents and tools use `AUTOBAHN_GATEWAY_URL` and
  `AUTOBAHN_GATEWAY_TOKEN` from the person's shell, documented in
  `docs/agents.md`. A tool that reads only `OPENAI_BASE_URL` can be given it
  per command; that is a billing variable for dispatch and stays out of
  worker environments.

## A3. Request tagging and the training label

Requests carry headers:

- `X-Autobahn-Job: <dispatch job id>`;
- `X-Autobahn-Task: <task ref>`, for example `AB-34`;
- `X-Autobahn-Caller: <free text>` for ad-hoc tools.

Dispatch already sets `AUTOBAHN_WORKER` to the job id in every worker's
environment, after the allowlist so it cannot be dropped
(`dispatch` pushes `WORKER_ENV` after `worker_env`), and would set `AUTOBAHN_TASK` (A2). pi's `models.json`
interpolates both into header values. `~/.pi/agent/models.json` is shared
with interactive pi sessions, where `AUTOBAHN_WORKER` is unset. pi 1.5.0
resolves an unset or empty variable to `undefined`
(`dist/core/resolve-config-value.js`, line 72, `env?.[name] ||
process.env[name] || undefined`), maps empty command output to `undefined`
as well, and throws "Failed to resolve ... header" for an `undefined`
header (`resolveHeadersOrThrow`, called at `dist/core/provider-composer.js`,
lines 307 and 469). Both `${AUTOBAHN_WORKER}` and a command that prints an
empty string would therefore fail every interactive request. The header
values use a command with a non-empty fallback:
`"X-Autobahn-Job": "!printf %s \"${AUTOBAHN_WORKER:-interactive}\""`, and
the same for `AUTOBAHN_TASK`. The endpoint records `interactive` as no
job.

Joining with attempts. The attempts table has no job id column
(`crates/autobahn-server/migrations/0003_training.sql`). The client's
idempotency key starts with the job id (`format!("{}-{}", sup.id,
now_nanos())` in `after_worker` and `stop`, and `<id>-recovered` in
`build_recovered_attempt_sync`, all in
`crates/autobahn-client/src/supervisor.rs`), so a join on that prefix works today but depends on
a format nobody promised. Task 3 adds a `job_id` column. Attempts already
carry token usage read from the trajectory (`input_tokens`,
`output_tokens`, `cache_read_tokens`, `turns`; `0005_attempt_usage.sql`).

The training label. An attempt's `model` field is the worker's model id,
for pi `<provider>/<model>` (`attempts.model`, `0003_training.sql`), and
training export reads it. A1 item 2 is what makes that label true when an
endpoint can route a name to several engines. autobahn also checks it. pi
1.5.0 sets `responseModel` on an assistant message only when a streamed
chunk's `model` differs from pi's model id
(`pi-ai/dist/api/openai-completions.js`, lines 346-347), so its absence
means the response named the requested model. The comparison is against
pi's bare model id, not the `<provider>/<model>` form in `attempts.model`.
Task 3 records the distinct `responseModel` values on the attempt and flags
the attempt when any differs from pi's bare model id (pi
`docs/message-types.md`, line 143, allows it to equal the requested
model). Whether `responseModel` reaches the session
JSONL that dispatch uploads is not checked; task 3 starts there. If it does
not, task 3 stops and reports: the fallback, reading the served model from
the endpoint by `job_id`, needs an endpoint query that A1 does not define,
and would be added to A1 first.

Per-job keys were considered: dispatch mints a key per job and revokes it at
job end. They cannot be spoofed by another caller. They need a minting API,
storage and a revocation path, and every caller of the endpoint is the
owner's own process, so spoofing is not the risk being managed. Reopen condition:
callers the owner does not run use the endpoint.

## A4. Dispatch when the endpoint queues or rejects

- Preflight runs in the `dispatch` call before the claim, so a failure
  returns an error naming the reason and leaves the task as it was. For a
  worker with `gateway = true`, dispatch calls `GET /v1/models` on the
  endpoint with the worker's token and fails if the endpoint is unreachable,
  answers 401, or does not list the worker's bare model id. A `gateway = true` pi worker must have a
  provider-qualified `model` (`<provider>/<model>`) passed to pi as
  `{model}`; config validation refuses one that does not. For a pi worker
  dispatch reads `models.json` from the pi agent
  directory the worker will use (`PI_CODING_AGENT_DIR` from a leading
  `env NAME=VALUE` in the worker command, else from the worker's
  environment, else `~/.pi/agent`), takes the worker's model entry's
  `baseUrl` if set, else its provider's (pi uses the model's first,
  `provider-composer.js`, line 88), and fails if it is not `[gateway].url`
  + `/v1`. It reads `GET /gateway/v1/limits` and fails for a worker whose
  model is in `long_hold_models` but not marked `needs_lease`; a 404 there
  means no long-hold models. Model names in `long_hold_models`, in a
  lease's `model` field and in `responseModel` are bare pi model ids, the
  part after `<provider>/`.
- For a model the worker config marks `needs_lease = true` (a model the
  endpoint may have to start capacity for, such as a long-context class
  with no fallback), dispatch takes a lease
  (A1 item 8) and starts the worker once the lease reports `serving`. If it
  does not within `lease_wait_s` (default 1800), or it reports
  `unsatisfiable`, dispatch releases the lease and releases the task into
  its prior state with the reason, as a failed start does today
  (`failed_start` in `supervisor.rs`, which calls `release_checked` with
  `release_state(prior_state)`). Dispatch asks for `ttl_s` = `lease_ttl_s` (default 120)
  and renews every `ttl_s / 3` from when it takes the lease, including while
  it waits. It takes a new lease when a `GET` or renew answers 404. It
  releases the lease when the worker's process group is dead (where
  `after_worker` in `supervisor.rs` writes `Phase::Finishing` with `slot =
  None`), so the endpoint does not hold
  capacity through the push and upload; the job-end call follows that
  write (A1 item 10). A 404 on the lease `DELETE` is ignored.
- The lease wait is a phase of AB-48's supervisor, `leasing`, after
  `queued` and before `starting` (`docs/design.md`, "Job supervisors", "1.
  The state file", `phase`; `Phase` in `jobfiles.rs` has no `leasing` on
  main; task 4, AB-83, adds it); for a worker without `max_jobs`, which has no queue and no
  slot, it follows `dispatching` directly (`supervise_main` in `supervisor.rs`
  goes from the `dispatching` that `dispatch` wrote to `Phase::Starting`
  when `max_jobs` is unset). Waiting for a worker slot first means a local slot sits idle
  during a lease wait, never endpoint capacity during a slot wait. As in
  AB-48's other phases, `job.state` stays `running`, so callers that match
  on `state` see no change, and AB-48's task lock keeps a second dispatch
  of the task out. The job keeps the worker slot it took in `queued`, and
  `state.json` records `slot` in `leasing`. The lease id goes into a new
  `state.json` field, `gateway_lease`, as soon as the `POST` returns. The supervisor renews the task
  lease during the wait as it does in `running`. Leaving `leasing` for
  `starting` runs the same check as leaving `queued` (`try_slots` in
  `supervisor.rs`: `lease_check`, which reads `get_task` and judges it with
  `lease_check_on`, then a
  `log_progress` that must return `worker_actor` as holder); on failure it writes `done` with `end =
  failed` and "the lease was lost while leasing" (`try_slots` writes "the
  lease was lost while queued" in the same way); it releases the gateway
  lease, sends the job-end call and closes the slot, but does not release
  the task, whose lease is no longer its own. If `get_task` or
  `log_progress` gets no response, it waits for the next round, as AB-48
  does on leaving `queued`. A
  lease timeout or `unsatisfiable` releases the gateway lease, sends the
  job-end call, releases the task into `prior_state` under the lease check
  and writes `end = start_failed`.
- `dispatch` returns the `Job` for a job in `leasing`, as it does for
  `queued`, otherwise its 360 s wait (`DISPATCH_WAIT` in `dispatch.rs`)
  would cancel a long lease wait. While the supervisor runs,
  `wait_dispatch` keeps waiting only in `dispatching`, in `starting`, and
  in `running` or `stopping` before the worker's exec is confirmed; it
  returns the job in every other phase, `queued` among them, except
  `recovering` and a `done` with `end = start_failed`, which it returns as
  errors. A new `leasing` phase therefore returns without a change there,
  and task 4's test pins that. If the supervisor is dead in any phase but
  `done` while `wait_dispatch` is still polling, it returns an error, and
  starts recovery first unless the phase is `dispatching`. A `leasing` job
  normally returns on the first poll that sees it, so `dispatch` fails only
  if the supervisor dies in `leasing` before a poll has seen it there.
  `cancel_job`, SIGTERM and AB-48's recovery handle `leasing` the same way:
  first release the task into `prior_state` under the lease check (SIGKILL
  can follow SIGTERM soon), then release the gateway lease named in
  `gateway_lease` and send the job-end call, each with a 5 s timeout; if
  those calls fail, the lease expires after `ttl_s`. Recovery reads
  `[gateway].url` and `token_file` from the job's `spec.json`, which
  records them for a `gateway = true` worker (`Spec.gateway` in
  `jobfiles.rs`), because it never sees the worker's environment. A job
  that got SIGTERM in `leasing` and then SIGKILL is recovered from
  `stopping` with `worker = null`, and that branch applies the same rule
  when `gateway_lease` is set.
- When a `gateway = true` job whose worker started ends, dispatch sends the
  job-end call (A1 item 10), whatever the outcome.
- During a job, a turn that fails after pi's own retries ends the worker
  with an error. pi retries a failed turn when its `errorMessage` matches
  pi's retry patterns (A1 item 7), up to `retry.maxRetries` 3 with a 2 s
  base delay (pi `docs/settings.md`, lines 128-130). An HTTP 5xx matches
  through the status at the start of the message; an SSE `error` event's
  `code` does not reach the check. Dispatch itself
  sees only the worker's exit status or its timeout (the `child.wait()` and
  `deadline` arms of `worker_stage` in `supervisor.rs`).
- What reaches the trajectory dispatch uploads (A5, "Measured"): the
  trajectory is pi's session JSONL from `--session-dir`. It holds one
  assistant message (a line with `"type": "message"` and `message.role`
  `"assistant"`) per failed attempt, each with `stopReason: "error"` and an
  `errorMessage` string, so a request pi retried three times leaves four.
  pi's `auto_retry_start` and `auto_retry_end` events (pi `docs/json.md`,
  lines 161-170) go only to stdout in `--mode json` and never reach the
  session JSONL.
- In the text mode dispatch uses, pi exits 1 after a final provider error
  and prints the `errorMessage` to stderr, which goes to the job's log; in
  `--mode json` it exits 0.
- The final error is the `errorMessage` of the last assistant message,
  when its `stopReason` is `"error"`. For an HTTP 503 with the JSON body A1
  item 4 requires, it is `503: ` followed by the body's `error` object as
  JSON (`503: {"code":503,"message":"no capacity","type":"unavailable_error"}`
  for the stub's body). For an SSE `error` event it is the event's
  `message` alone.
- When that final error starts with `503: ` or with
  `inference_unavailable: ` (A1 item 7), dispatch records the attempt's
  failure reason as `inference_unavailable`, so these runs can be told
  apart from task failures in review and training export. pi records its
  idle timeout as `terminated`; whether a connection the endpoint closes
  mid-stream gives the same text was not checked. Task 4 does not match
  `terminated`, because an endpoint that meets A1 items 4 and 5 never lets
  the idle timeout pass. Attempts have no failure-reason column today
  (`0003_training.sql` has `outcome` and free-text `error`); task 4 adds
  one.

## A5. Worker timeouts while requests wait

- pi's idle timeout is 300 s (A1). An endpoint that meets A1 items 4 and 5
  never leaves a pi request silent that long.
- pi's `retry.provider.timeoutMs` defaults to `httpIdleTimeoutMs` and is
  described as "Provider request timeout" (pi `docs/settings.md`, line
  132). Before headers, two timers bound the wait, both 300 s by default:
  `retry.provider.timeoutMs`, passed as the OpenAI SDK's `timeout`
  (`pi-ai/dist/api/openai-completions.js`, line 195), and undici's
  `headersTimeout`, set to `httpIdleTimeoutMs` (`configureHttpDispatcher`
  in pi's `dist/core/http-dispatcher.js`). This half is read from the
  source, not measured. A1 item 4's 240 s cap keeps the wait under both.
  The SDK clears its timer when `fetch` resolves, at headers
  (`node_modules/openai/client.js`, lines 991-1024); after that only the
  idle timeout applies, as measured in task 5 ("Measured" below). pi has
  no per-model value for it (`docs/settings.md` documents it as a global
  setting); a per-worker value would need the worker command wrapped as
  `env PI_CODING_AGENT_DIR=<dir> pi ...` with its own copy of `models.json`
  and settings (pi `docs/environment-variables.md`, line 81), because
  `worker_env` copies only names from the MCP process's own environment
  (`Dispatcher::worker_env`).
- A job's wall-clock timeout counts time spent waiting for the endpoint.
  AB-32's pi-local attempt timed out at 3600 s with about 2 minutes per
  turn (AB-32 in the autobahn tracker; not in this repository).
  Workers have `max_minutes` (alias `timeout_minutes`), 1-1440, default 240,
  a hard cap from the spawn, and `idle_timeout_minutes`, default 20, which
  stops a worker that shows no progress for that long (`WorkerConfig` in
  `crates/autobahn-client/src/config.rs`; docs/design.md, "Worker
  deadlines"). Time a worker spends waiting on the endpoint without writing
  output counts toward the idle timeout as well as the cap. Each pi model id
  is a separate worker, so a long-context worker sets its own values; no new
  setting is needed.

### Measured

Against pi 1.5.0 (Homebrew `pi-coding-agent` 1.5.0, macOS, run on
2026-12-03), with the stub endpoint and tests in
`crates/autobahn-client/tests/pi_endpoint.rs`. Each test runs `pi -p` with
dispatch's flags plus `--offline` and `--no-tools`, and its own
`PI_CODING_AGENT_DIR`, whose `models.json`
points one `openai-completions` model at the stub. The stub sends 200 and
SSE headers at once, then follows a script, except for the HTTP 503 test,
where it sends the status with a JSON body and no stream. It records when
each request arrived and when pi closed it.

| Test | Settings | Stub | Result |
| --- | --- | --- | --- |
| `pi_waits_through_a_pinged_hold_longer_than_its_timeouts` (ignored, run by hand) | pi defaults | `: ping` every 30 s for 930 s, then content | one request, no `auto_retry_*` events, the stub's script ran to its end, exit 0 after 930.2 s; the session JSONL holds one assistant message with `stopReason: "stop"` |
| `a_silent_hold_ends_at_the_idle_timeout` (ignored, run by hand) | pi defaults | first request silent for 420 s, later ones answered at once | pi closed the first request 301.4 s after it arrived (301.6 s in an earlier run), emitted `auto_retry_start` with `errorMessage: "terminated"`, and the second request succeeded |
| `pi_waits_through_a_pinged_hold_scaled_down` | `httpIdleTimeoutMs` and `retry.provider.timeoutMs` 10,000 | ping every 3 s for 31 s, then content | one request, completed, exit 0 after 31.4 s |
| `a_silent_hold_ends_at_the_idle_timeout_scaled_down` | as above | first request silent for 31 s | closed 10.5 s after it arrived; `terminated`; retried |

Mutation: with the pings removed from the scaled-down test, pi closed each
of four requests about 10.5 s after it arrived, gave up after three retries
with `finalError: "terminated"`, and the test failed.

So `retry.provider.timeoutMs` does not bound a request whose headers have
arrived, and pi's idle timeout is reset by SSE comment lines. A1 item 4's
long hold needs no change to pi's settings.

SSE `error` events and an HTTP 503, each answered to every request, with
`retry.baseDelayMs` 100 to keep the runs short (the retry count and the
retry decision are pi's defaults):

| Stub sends | Retried | Session JSONL (the uploaded trajectory) | Exit, text mode |
| --- | --- | --- | --- |
| a ping, then `data: {"error": {"code": 503, "message": "inference_unavailable: hold limit of 900 s passed", "type": "unavailable_error"}}` | no; one request, no `auto_retry_*` events | one assistant message, `stopReason: "error"`, `errorMessage` the `message` text exactly, `content: []` | 1 (0 in `--mode json`) |
| the same with message `inference_unavailable: service unavailable, hold limit passed` | yes; `auto_retry_start` three times, then `auto_retry_end` with `success: false` and that text as `finalError`; four requests | four such assistant messages; no `auto_retry_*` entries | 1 |
| a content chunk `do`, then an `error` event with message `engine stopped mid-response` | no | one assistant message with `content` `[{"type":"text","text":"do"}]`, `stopReason: "error"` and that `errorMessage` | 1 |
| HTTP 503, `Retry-After: 1`, body `{"error": {"code": 503, "message": "no capacity", "type": "unavailable_error"}}` | yes, three times; four requests | four assistant messages with `errorMessage` `503: {"code":503,"message":"no capacity","type":"unavailable_error"}` | 1 |

pi decides whether to retry from the error text alone
(`isRetryableAssistantError` in `pi-ai/dist/utils/retry.js`): the SSE
event's `code` and `type` never reach it, and the HTTP status reaches it
only as the `503` at the start of the message. For the 503, pi announced
retry delays of 100, 200 and 400 ms (`delayMs` in `auto_retry_start`),
doubling from the `retry.baseDelayMs` 100. Each retry reached the stub at
least its announced delay, and less than the 1 s in `Retry-After`, after the
previous request.

From the source (not measured): pi 1.5.0's default `retry.baseDelayMs` is
2000 (`pi-coding-agent/dist/core/settings-defaults.js`). `retryDelayMs` in
`pi-ai/dist/utils/retry.js` doubles it per attempt with no jitter, so with
`retry.baseDelayMs` unset the three delays are 2, 4 and 8 s. For the
`openai-completions` API these runs use, `Retry-After` and `retry-after-ms`
are read only for `retry.provider` retries (`getRetryDelayMs` in
`pi-ai/dist/utils/provider-retry.js`), whose
`retry.provider.maxRetries` defaults to 0 (`options.maxRetries ?? 0`).

## A6. Agents do not start inference servers

No control here stops a process from running `llama-server`; workers run as
the owner's user without a sandbox. autobahn detects stray engines that its
workers leave, stops them, and reports them where the reviewer of the
attempt will see them.

### Worker prompt

Add to the worker prompt template: "Do not start an inference server
(llama-server, vLLM, ollama, mlx_lm.server or any other). If the
task needs a model, use the gateway at `$AUTOBAHN_GATEWAY_URL` when it is
set." This changes
the template version recorded on attempts (AB-42).

### Supervisor sweep after each job (task 1, AB-80)

After the worker's process group is killed (the `dispatch::kill_group` call in
`worker_stage`, before `after_worker` writes `finishing`), the supervisor
lists every process of the user (`proc_listpids(PROC_UID_ONLY, uid)` on
macOS, every `/proc/<pid>` owned by the user on Linux) and reads each one's
environment with `procs::environment`, which AB-48's recovery already uses
(`KERN_PROCARGS2` on macOS, `/proc/<pid>/environ` on Linux). AB-48's own
enumeration, `procs::group_members` as used by `kill_group_matching`, is
limited to one process group, so the user-wide listing is new and nothing
in `supervisor.rs` or `procs.rs` sweeps by environment across groups on main.
A process whose environment has the entry
`AUTOBAHN_WORKER=<job id>` is a leftover. A process whose environment reads
as empty is treated as not matched. `kill_group_matching` marks a round
incomplete and repeats it when a non-zombie member's environment cannot be
read or reads as empty and the member does not match by other means (the
worker by pid and start time), which suits a single group but not a user-wide
listing, where every Apple platform binary returns an empty one (below).
When the supervisor itself is lost, `recover_main` calls
`procs::kill_worker_group` and `procs::kill_owner_group`, which kill only
within the worker's group and the dead supervisor's group; task 1 has
recovery run the same user-wide sweep after them. The environment is inherited across
`setsid`, `setpgid` and double forks, so this finds processes that left the
group. For each leftover the supervisor records pid, command line and
listening TCP ports, sends SIGTERM, then SIGKILL after 5 s. The job result and
the handoff get a "Leftover processes" section listing them.

Shared daemons are excluded by an allowlist of executable names in
client.toml's `[sweep]` table, defaulting to `sccache`, `gpg-agent`, `ssh` (a ControlPersist
master serves other sessions' connections over a shared socket) and
`git-credential-cache--daemon`. The rustc wrapper is sccache (`~/.cargo/config.toml`), and
its server daemon detaches and keeps the environment of whichever process
started it; if a worker's build started it, killing it after the job would
break other jobs' builds that use it. An excluded process is listed in the
handoff but not killed.

During the job, the supervisor also checks every 30 s for a listening socket
owned by a marked process that is a known engine, kills it and logs it. A
known engine is matched on the executable name (`llama-server`, `ollama`,
and others listed in client.toml's `[sweep]` table) or on the command line (`vllm`, `mlx_lm.server`,
`sglang.launch_server`, which run as `python -m ...`). Only known engines are
killed during the job, because tests legitimately start servers:
the `setup` function in `crates/autobahn-client/tests/supervisor.rs` binds a
TCP listener for its stub server (`tests/dispatch.rs` has the same in its own
`setup`).

What evades the sweep:

- a process started with a cleared environment (`env -i`);
- a process started by launchd (`launchctl submit`, `open`), which does not
  inherit the worker's environment;
- on macOS, an Apple platform binary (`/bin/sleep`, `/bin/sh`,
  `/usr/bin/git`): `KERN_PROCARGS2` returns its arguments but no environment
  on macOS 27.2 (`docs/design.md`, "Job supervisors", "Deviations in the
  implementation"). An
  inference engine is not a platform binary, but a `/bin/sh` wrapper left
  running is missed.

An endpoint that starts engines removes `AUTOBAHN_WORKER` from their
environment (A1 item 9), so this sweep does not kill them.

### As built (AB-80)

AB-186 built the after-job sweep, with differences from the text above: it
sends SIGKILL with no SIGTERM first, it records each process's executable and
working directory and not its command line, its results are job warnings and
not a handoff section, and it also matches some processes whose environment
cannot be read. AB-80 added the keep list, the in-job engine check, the
listening ports and the prompt line. The prompt line adds "on this machine",
and the default keep list has no `ssh`. `docs/design.md`, "Ending a job's
processes", describes the current behaviour.

### AB-45

AB-45 checks for processes and worktrees left by autobahn's own test suite
(`test-support/hygiene.rs`, merged in 112df12). It does not watch dispatched
workers, so it does not detect a worker's engine. Its `ps` parsing and
path-matching code may be reusable in the sweep; nothing else carries over.
It also removes every `AUTOBAHN_*` variable except the three in
`KEPT_VARS` from a test binary's environment before the tests run
(`test-support/hygiene.rs`, module comment and `init`), so a process a test
starts does not carry the dispatched job's `AUTOBAHN_WORKER` and the sweep
does not kill it.

## Open questions for the owner

1. Failure reason: is a separate `inference_unavailable` failure reason on
   attempts (A4) wanted, or should these runs stay ordinary failures with a
   note?
2. A flagged training label (A3): when a served model differs from the
   requested one, should training export drop the attempt, or keep it with
   the flag?
3. Lease wait: is 30 minutes the right default for dispatch to wait for a
   model that needs a lease before giving the task back (A4)?

## Proposed implementation tasks

The tasks are filed in the autobahn tracker: task 1 is AB-80, task 2 AB-81,
task 3 AB-82, task 4 AB-83 and task 5 AB-84. Each depends only on
the contract in A1 and is tested against a stub endpoint, so none waits for
interchange. AB-48 is merged (#7), which tasks 1 and 4 depend on. The
job-end call, first part of task 4, shipped by itself in AB-2347 and covers
jobs that `recover_main` ends. Tasks 2 to 5 in order.

### 1. Detect and stop a worker's leftover processes

- After a job, the supervisor lists the user's processes, finds those with
  `AUTOBAHN_WORKER=<id>` in their environment, records them with listening
  ports, and kills them, except allowlisted shared daemons (A6). An empty
  environment counts as not matched. Recovery (`recover_main`) runs the same
  sweep when the supervisor was lost.
- During a job, known engines (by executable name or command line) with a
  listening socket and the marker are killed and logged.
- The worker prompt gets the line in A6.

Acceptance criteria:

- A test helper binary built by the test suite (not an Apple platform
  binary, whose environment macOS does not return) calls `setsid()` itself,
  then sleeps. A test worker starts it and exits. After the job no helper is
  running and the job's handoff lists it. Mutation: disable the sweep; the
  test fails. (`setsid(1)` is not installed on macOS, and a `nohup` child
  stays in the worker's group, where the existing `killpg` already kills
  it, so neither tests the sweep.)
- The same helper started under the name `sccache` is listed and not killed;
  the test kills it itself, so AB-45's leftover check passes.
- A test worker that starts a fake engine (the test helper, named
  `llama-server`, listening on a port) stays running until the engine is
  gone. The engine is killed within 60 s, the test asserts the job was
  still running at that time, and the job log names it. Mutation: disable
  the 30 s in-job check; the test fails.
- A helper started with `env -i` is not found; the test documents it and
  kills the helper itself.
- A recovery after the supervisor is killed with SIGKILL also removes a
  `setsid()` helper started by the worker.
- Gates: `cargo fmt --all -- --check`, `cargo clippy --workspace
  --all-targets -- -D warnings`, `cargo test --workspace --all-targets`.

### 2. Point workers at an endpoint

- client.toml `[gateway]` table (`url`, `token_file`) and per-worker
  `gateway = true`; dispatch sets `AUTOBAHN_GATEWAY_URL`,
  `AUTOBAHN_GATEWAY_TOKEN` and `AUTOBAHN_TASK` after the allowlist (A2).
- `docs/agents.md` and the README's worker section describe the pi provider
  and the headers.

Acceptance criteria:

- A dispatched test worker with `gateway = true` sees both variables and
  `AUTOBAHN_TASK`; a worker without it sees neither gateway variable.
  Mutation: do not set `AUTOBAHN_GATEWAY_TOKEN`; the test
  fails.
- A missing or unreadable token file fails the dispatch with a message
  naming the path, before the claim; the task is unchanged.
- Against a stub endpoint that records headers, a pi request through a
  provider configured as in A2 carries `X-Autobahn-Job` and
  `X-Autobahn-Task`; an interactive pi request with `AUTOBAHN_WORKER` unset
  succeeds and is recorded as `interactive`. Mutation: drop the
  `:-interactive` fallback; the interactive request fails with pi's
  header-resolution error. The test needs the `pi` CLI; I do not know
  whether rack-ci's `pi` target has it, so the test skips with a printed
  reason when `pi` is not on PATH, and the task records the result and the
  mutation from a local run.
- Gates as in task 1.

### 3. Job id and served model on attempts

- Migration adding `job_id` and `served_models` (the distinct
  `responseModel` values, A3) to attempts; the client sends both; the
  server stores them.
- First step: check whether `responseModel` reaches the session JSONL. If
  not, the task stops and reports, as A3 says.
- Training export carries `served_models` and a mismatch flag; the old
  label `local-mac/qwen3.8-27b` maps to `gateway/qwen3.8-27b-q8_0`, taken
  from a mapping in config so later renames need no code change.

Acceptance criteria:

- A recorded attempt has `job_id` equal to the dispatch job id; one
  recorded by an older client has NULL.
- A fake worker that writes a `pi-session-jsonl` trajectory in which one
  turn's `responseModel` differs from the requested model is flagged, so
  the test needs no pi CLI. Mutation: skip the comparison; the test
  fails.
- Gates as in task 1.

### 4. Dispatch preflight, leases and inference failures

- `GET /v1/models` before starting a `gateway = true` worker; a lease for
  `needs_lease = true` models with renew, re-take on 404 and release; a
  migration adding a failure-reason column to attempts, and the
  `inference_unavailable` reason (A4). Task 5 found which pi record of the
  final provider error reaches the uploaded trajectory, and its form (A4).

Acceptance criteria:

- With the stub endpoint down, `dispatch` returns an error naming the
  endpoint, does not claim the task, and the task's state is unchanged.
- With a stub that reports a lease `pending` for 20 s then `serving`, the
  worker starts after it serves; with one that never serves, dispatch
  releases the lease after `lease_wait_s` and releases the task into its
  prior state; with
  one that answers `unsatisfiable`, dispatch stops waiting at once. The
  lease is released when the job ends.
- A job that runs longer than `ttl_s` keeps its lease by renewing; when the
  stub answers a renew with 404, dispatch takes a new lease. Mutation:
  disable renewal; the stub drops the lease and the test fails.
- A stub that reports `pending` for longer than `ttl_s`, then `serving`,
  receives renewals during the wait, and the job is in phase `leasing`
  with `state = running` until the worker starts. Mutation: renew only after the worker starts; the test
  fails.
- With a lease that stays `pending` longer than `dispatch`'s own wait (made
  configurable for the test), `dispatch` returns `Ok` with the job in
  `leasing`. Mutation: treat `leasing` as keep-waiting; the test fails.
- A task lease that expires during `leasing` (modelled on
  `a_queued_job_with_an_expired_lease_leaves_the_queue` in
  `crates/autobahn-client/tests/supervisor.rs`) ends the job with `end = failed` and the
  worker never starts. Mutation: skip the check on leaving `leasing`; the
  worker starts and the test fails.
- `cancel_job` on a job in `leasing` releases the lease, sends the job-end
  call and releases the task into its prior state. Killing the supervisor
  in `leasing` and running recovery does the same.
- A pi worker whose `models.json` `baseUrl` differs from `[gateway].url` +
  `/v1` is not started, both when the provider's `baseUrl` differs and when
  the model entry overrides it, and with the agent directory given by a
  leading `env PI_CODING_AGENT_DIR=...` in the worker command. Mutation:
  skip the check; the test fails.
- A stub whose limits list the worker's model in `long_hold_models` while
  the worker config does not mark it `needs_lease`: dispatch does not start
  the worker.
- A stub that answers `POST /gateway/v1/leases` with 404 is treated as
  having no leases, and the worker starts.
- A fake worker that writes a `pi-session-jsonl` trajectory ending in the
  final provider error for the stub's 503 (an assistant message with
  `stopReason: "error"` and an `errorMessage` starting `503: `, A4) is
  recorded with `inference_unavailable`, and so is one for an SSE `error`
  event (`errorMessage` starting `inference_unavailable: `), so the test
  needs no pi CLI. Controls: a fake worker that fails a test command, and
  one whose trajectory ends in `errorMessage: "terminated"`, are recorded
  without it. Mutation: skip the error match; the first test
  fails.
- Gates as in task 1.

### 5. Timeouts while requests wait

- Confirm A5's reading that pi's `retry.provider.timeoutMs` bounds only
  the time to response headers, with a stub that sends headers, then a
  comment line every 30 s for longer than the stub's `long_hold_s` (set to
  900 s), then content.
- Determine what pi does with an SSE `error` event inside a 200 stream
  (A1 item 7): whether it emits `auto_retry_start` and retries, and what
  reaches the trajectory.

Acceptance criteria:

- The stub test's result is recorded in this document, with the pi
  version; if it contradicts A5, A5 and A1 item 4 are revised before
  workers move to the endpoint. Mutation: drop the comment lines; pi fails
  at 300 s. It runs for more than 15 minutes, so it is `#[ignore]`d and
  run by hand, and it skips with a printed reason when `pi` is not on PATH;
  the result is recorded from a local run.
- The SSE `error` result is recorded in this document, and A4's
  `inference_unavailable` match uses what reaches the trajectory.
- Gates as in task 1.

Result (AB-84): A5's reading holds; see A5, "Measured". A1 item 7
requires the `inference_unavailable: ` prefix on every `error` event's
`message`, because pi keeps only that text, and A4 states
what reaches the trajectory for task 4's match.
