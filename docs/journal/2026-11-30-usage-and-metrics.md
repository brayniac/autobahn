---
status: shipped
opened: 2026-11-30
updated: 2026-12-01
task: AB-33
branch: task/ab-33
prs: [33]
---
# Per-attempt usage and a public Prometheus /metrics

Status: shipped. Retrospective entry, reconstructed from the body of PR #33 and
its commit message (83eef78); opened is the merge date.

## What landed

All from PR #33 (83eef78):

- Migration 0005 adds usage columns to `attempts`: input, output, cache-read
  and cache-write tokens, turns, API ms and notional cost.
- `crates/autobahn-server/src/usage.rs` fills them at ingest from the uploaded
  trajectory, before the write transaction. For `claude-stream-json` it reads
  the last `result` line. For `pi-session-jsonl` it sums assistant messages.
- Bounds: counts are integers in 0..=1e12 and cost is finite in 0..=1e6 USD.
  For pi, an out-of-range message value is left out of the sum and a sum over
  the bound is capped.
- `training-backfill-usage` fills attempts that have a stored trajectory, one
  row at a time.
- `GET /metrics` serves Prometheus text with `TOTAL()` sums labelled `model`,
  `agent` and `project`: attempts by outcome, reviews by verdict, claims
  checked and unsupported, tokens by kind, turns, wall and API seconds, cost.
  Code in `crates/autobahn-server/src/metrics.rs`, `api.rs` and `main.rs`.
- `AUTOBAHN_METRICS_EXCLUDE_PROJECTS` and `--metrics-exclude-project` list
  projects that contribute to no series. The list is the union of both. Each
  entry is trimmed and upper-cased. An invalid key or a non-UTF-8 env value
  stops the server from starting. An entry matching no project logs a warning.
- `docs/design.md`, "Usage and metrics".

## Decisions

- `/metrics` needs no token, because the server is on the local network and
  the series are counts (PR #33 body).
- `/metrics` has a Host check: the Host must be an IP literal, loopback, or an
  `--allowed-host` name, otherwise 403. This stops a web page using DNS
  rebinding to read it (PR #33 body).
- The exclusion filter is on all six queries in `metrics.rs` (PR #33 body).

## Ruled out

Findings that rejected earlier review rounds (PR #33 body, "Review"). Each
describes a defect, not a considered alternative, and the PR gives no reopen
conditions:

- Unchecked `SUM` overflow made `/metrics` return 500 permanently; the bounds
  above are the fix.
- The exclusion list failed open four ways: spaces or lowercase entries, the
  flag replacing the env var, and a non-UTF-8 env value.
- The env var and flag wiring had no tests.

## Verification

From PR #33 body: six review rounds; the final review of 2d97bf6 said merge,
every mutation it ran was caught, and the branch merged cleanly onto main. I
did not re-run them for this entry.

## Left to do

PR #33 body ("Not covered"); it says the first three were filed as a follow-up
task, with no key given:

- An attempt whose trajectory is over 16 MiB has no usage, because
  autobahn-client drops the trajectory before upload.
- `/metrics` runs its queries without a shared read transaction, so one scrape
  can be off by one.
- pi parsing runs on an async worker thread.
- Whether Claude Code's `result.usage` includes subagent calls has not been
  checked against a real capture.

After deploy, run `sudo autobahn-admin training-backfill-usage` once on the VM
(PR #33 body). Migration 0005 is additive.
