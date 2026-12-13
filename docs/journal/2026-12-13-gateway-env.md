---
status: shipped
opened: 2026-12-13
updated: 2026-12-13
task: AB-81
branch: task/ab-81
prs: []
commits: [56d3ffe, 511e3b0, fc56ca1, d9a316c]
---
# Gateway config and worker environment

Status: shipped.

## Goal

Task 2 of `docs/inference-gateway.md` (sections A1 to A3): let a dispatched
worker reach an OpenAI-compatible endpoint with its own token. Follows
[the design entry](2026-12-02-inference-gateway.md).

## What landed

- `GatewayConfig` and the `gateway` and `needs_lease` worker keys
  (`crates/autobahn-client/src/config.rs`).
- `Dispatcher::dispatch_with` (`crates/autobahn-client/src/dispatch.rs`) sets
  `AUTOBAHN_GATEWAY_URL` and `AUTOBAHN_GATEWAY_TOKEN` for a gateway worker and
  `AUTOBAHN_TASK` for every worker.
- The pi provider in `docs/agents.md`, "pi against the inference gateway".

## Decisions

- The token file is read before the claim, so a bad file leaves the task
  unchanged. The value travels in `Payload.worker_env` to the supervisor, so a
  queued job keeps the value read at dispatch.
- Trailing whitespace is removed from the token. Leading whitespace is kept.
- An empty token file is refused.
- `gateway` and `needs_lease` are `skip_serializing`, so a client from before
  these keys can still read a job's `spec.json`.
- The pi tagging headers are `!printf` commands with a shell fallback.

## Ruled out

- A `${AUTOBAHN_WORKER:-interactive}` header template. In pi 1.5.0
  `dist/core/resolve-config-value.js`, `parseConfigValueTemplate` keeps a
  `${...}` whose name fails `ENV_VAR_NAME_RE` as literal text. Reopen if pi
  adds fallback expansion.
- A plain `${AUTOBAHN_WORKER}` header: `resolveTemplate` returns `undefined`
  for an unset variable and `resolveConfigValueOrThrow` throws. Reopen if pi
  drops unset headers instead.

## For the lease task

`gateway` and `needs_lease` are not in `spec.json`, so the supervisor does not
have them. The lease task has to pass what it needs another way.

## Verification

Each mutation below failed a test:

- removing the token's or the URL's entry from `GatewayConfig::resolve`, or the `AUTOBAHN_TASK` push in `dispatch_with`;
- treating every worker as `gateway = true`;
- dropping the `:-interactive` fallback from the job header;
- dropping `worker_env.extend(gateway_env)`;
- removing the token trim;
- resolving the gateway after `claim_task` and releasing on error.

The pi test needs `pi` on PATH and skips without it. It ran here with pi 1.5.0.
Whether rack-ci's runners have `pi` is not known.
