---
status: open
opened: 2026-12-02
updated: 2026-12-02
task: AB-34
branch: task/ab-34
prs: []
---
# Design: inference gateway and on-demand engines

Status: open. The design is written (`docs/inference-gateway.md`) and waits
for the owner's review. No implementation task is filed.

## Goal

Stop agents from starting inference servers themselves. Put an
OpenAI-compatible gateway in front of engines that are started on demand on
the Mac or on a rack 4090, tag requests with the dispatch job, and detect
stray engines. Two stray servers seen on 2026-12-02 are in the task body and
in the design's "Problem" section.

## Result so far

Recommendation, with reasons in `docs/inference-gateway.md`:

- A thin Rust service (`autobahn-gateway`, roles `gateway` and `engined`),
  first on the MacBook under launchd, gateway on loopback.
- Engines keyed by host, engine, model file, per-slot context and slots;
  shared; reference count of in-flight requests plus leases; idle timeout.
- Mac admission by a byte budget (weights + KV estimate, then measured
  footprint), idle-LRU eviction, bounded wait, then 503.
- No bytes to a waiting caller until an engine slot takes the request, a
  wait limit of at most 240 s (under pi's 300 s `httpIdleTimeoutMs`) that
  includes slot queueing in the gateway, and llama-server's SSE pings
  forwarded after headers. Requests never start or wait for a rack engine;
  leases start them.
- Rack engines as an experiment with a background `anvil-vm` `run` step and
  a blocking host step, addressed by `data_address = "auto:1"`, held by
  gateway heartbeats and ended by an in-guest watchdog when they stop, gated
  on a measurement spike (task 6 in the design).
- Header tagging (`X-Autobahn-Job`, `X-Autobahn-Task`), SQLite request rows,
  Prometheus `/metrics`, a `report` command.
- Detection: post-job user-wide sweep for processes carrying
  `AUTOBAHN_WORKER=<id>` (needs AB-48), with a shared-daemon allowlist
  (sccache); an unmanaged-engine detector in `engined` that labels each
  engine by origin and never kills a SystemsLab job's; and a prompt line.

Facts measured for the design on 2026-12-02, each a single observation:

- The :8081 engine's weights file is 29,047,084,288 bytes (`ls -l`), so it
  does not fit a 24 GB RTX 4090 at q8_0.
- That engine logged `model loaded` 9.4 s after start
  (`~/.local/state/autobahn/llama/llama-server.log`, line 26).
- Its counters (`curl 127.0.0.1:8081/metrics`): 19,432 s generating 213,644
  tokens; 4,246 s on 643,019 uncached prompt tokens; 7,950,860 cached prompt
  tokens.
- llama-server b10502 has a router mode (`--models-max`,
  `--models-autoload`, `--sleep-idle-seconds`; `llama-server --help`).
- pi 1.5.0 interpolates environment variables into `models.json` `apiKey`
  and header values (`docs/models.md`, line 65 in the installed package).
  Not tested.

SystemsLab's `read_guide` returned 403 from the MCP server and from
`systemslab mcp`. The guides were read from their source,
`docs/guides/*.md` in the systemslab repository at ce1e87690. The design's
table "Rack engines as SystemsLab jobs" lists each capability as documented,
partly provided, not provided, conflicting or not verified, with its source.
Whether `systemslab experiment cancel` ends a running experiment is
conflicting: local-lab `vm.md` section 7 and the CLI help say cancel applies
to queued experiments, while infra `vm-jobs.md` says cancel signals the
action's process group and the guest is torn down. local-lab `vm.md` section
3 says a cancel ends a run whose `anvil-vm` step is in the background, and
that a job whose only step is `anvil-vm` cannot be interrupted. The design
uses the background shape and does not depend on cancel to stop an engine.

## Review findings

A fresh-agent review of 1cfb196 returned "fix first" with four blocking
findings, all fixed in the next commit:

- SSE keepalive comments while waiting would commit a 200 and rule out the
  503 and failover the design promised. Replaced by sending nothing until an
  engine is ready, with the wait capped below pi's HTTP idle timeout.
- Task 1's test used `setsid sleep` and `nohup sleep`. `setsid(1)` is not on
  macOS, a `nohup` child is already killed by the group kill, and macOS
  returns no environment for platform binaries such as `/bin/sleep` (AB-48
  design, "Deviations in the implementation"). The test now uses a helper
  binary that calls `setsid()`; the sweep enumerates all of the user's
  processes, not AB-48's group-scoped listing.
- The capability table said there was no model store and no endpoint
  discovery. infra `docs/guides/vm-jobs.md` documents `slipway pull` in a
  guest (with a measured fixture) and `data_address = "auto:N"`, computable
  from the experiment id. The log-scraping ready line was dropped.
- Cancel was marked documented; the sources conflict (above).

A second fresh-agent review, of 625c8ee, returned "fix first" with two
blocking findings, fixed in the following commit:

- Requests beyond an engine's slots were left to queue inside llama-server,
  which sends headers only when a slot starts the request, so the wait
  escaped the gateway's 240 s limit and could pass pi's 300 s timeout. The
  gateway now tracks free slots and queues in itself.
- The rack engine's watchdog read llama-server's request counters and could
  not see gateway leases, so a lease with no traffic did not hold the
  engine. The watchdog now ends the job when gateway heartbeats stop, and
  the gateway heartbeats while leases or requests exist.

Its other findings, also applied: requests never start rack engines (only
leases do); unmanaged engines count their weights file; the gateway token
comes from a file because `resolve_token` reads the MCP process's
environment; pi sends `X-Autobahn-Max-Wait: 240`; `systemslab queue` prints
no tags; an empty environment is not a match in the user-wide sweep, and
recovery runs the sweep too; `engined` strips `AUTOBAHN_WORKER` from
engines; the slipway pull rate (about 860 Mb/s) and its cost for a 16-17 GB
model; the engine alias check against `auto:` subnet collisions.

A third review, of 8acbdd6, returned "fix first" with one blocking finding
(plausible): nothing said the gateway forwards llama-server's SSE comment
pings, and without them a long prefill (about 337 s for the :8081 engine's
largest prompt at its average prefill rate) would pass pi's 300 s body idle
timeout. The design now forwards every upstream SSE line. Its other
findings, also applied: the single-step `run` shape cannot be interrupted
(local-lab `vm.md` section 3), so the rack job is a background `anvil-vm`
step plus a blocking host step; heartbeat timing against the idle limit;
gateway engines no longer yield to each other; a gateway-restart rule;
slot-aware selection and slot release; `auto:` addresses are reached at L2
on the data network, so the gateway's host must be on that network
(revised after the fourth review: the Mac at home may be);
pi's retries on 503; attempt usage columns as a cross-check; the stale
`env` sentence; Hugging Face model ids in the budget.

A fourth review, of 901c636, returned "fix first" with two blocking
findings in the rack job shape, fixed in the next commit: the host step's
liveness polls would have counted as heartbeats and kept the engine alive,
and the heartbeat listener, left running after the watchdog, would have held
the payload's ssh channel open until `payload_timeout` (local-lab `vm.md`
section 2). The listener now has separate heartbeat and liveness paths, and
the payload kills both processes before exiting. Its other findings, also
applied: host selection by job tags; a bounded first wait and three
failures in the host step; the Mac at home may be on the data network; the
restart criterion moved to task 3; in-flight counts not persisted; rack
engines are not revived after the routing cutoff; queued experiments of an
abandoned lease are cancelled; the prefill figure restated as derived;
`sse_ping_interval` stripped from request bodies.

A fifth review, of 893dcef, returned "merge" with no blocking findings. Its
findings were applied in the next commit: the prefill figure now uses the
context high watermark (50,903 tokens, about 337 s cold) instead of an
AB-32 per-turn figure that counted cached tokens; the acceptance bounds
allow 150 s after the idle limit for the host step and teardown; the
watchdog's idle clock starts at start; the host step runs with `set +e`;
`shape`; how step 2 finds the slot under `run`; adding an address needs a
privileged helper; per-engine secrets; the restart cutoff and lost rack
engines; the pi token cross-check compares uncached tokens.

First-review non-blocking findings also applied: pi's 300 s timeout; dispatch injecting
the gateway URL and token; peak footprint excludes mmapped weights;
unmanaged engines from SystemsLab jobs; sccache exclusion; the third route
by which a worker's process outlives a job; the 4090 fit stated by context;
unset `${AUTOBAHN_WORKER}` in interactive pi; matching `python -m` engines;
`--no-kv-unified`; weights counted once per file.

## Decisions

- Thin Rust proxy over LiteLLM: LiteLLM does not manage engines, its
  Prometheus metrics may be enterprise-only (not settled), it needs Postgres
  for keys, and its PyPI package shipped a credential stealer twice in 2026.
  Details and sources in the design, section 1.
- Gateway on the Mac first: callers and the only engine are there, and the
  laptop changes address (`fleet/hosts/macbook.toml` in brayniac/infra).
- Same weights and quantization for every backend of a logical model, so
  `attempts.model` stays correct.
- No replay after the first response byte.

## Ruled out

- LiteLLM proxy. Reopen when more than two hosted providers with
  non-OpenAI request formats are needed.
- llama-server router mode as the manager: count limit, one host, no
  tagging. Reopen if rack engines are a no-go and a one-model limit is
  acceptable on the Mac.
- Mac engines as SystemsLab jobs: a job makes the host exclusive (local-lab
  `SKILL.md`), a cancel on a Mac does not stop the job's processes, and a
  sleeping Mac is dropped (local-lab `operations.md`). Reopen if SystemsLab on macOS gains process
  cleanup on cancel and non-exclusive jobs.
- Per-engine launchd plists: no guarantee beyond a supervised child of a
  launchd-managed `engined`. Reopen if `engined` restarts often.
- Per-job gateway keys: minting and revocation for no gain while every
  caller is the owner's process. Reopen when other people's agents call the
  gateway.
- SSE keepalive comments while a caller waits: they commit the response
  before a 503 or failover is decided. Reopen if a caller needs waits longer
  than its idle timeout and accepts an SSE error event as the only failure.
- Reading a ready line from the live experiment log for the rack engine's
  address: `data_address = "auto:N"` gives a computable address, and a
  detached unit's output is pulled only at `stop`. Reopen if `auto:` cannot
  be used (anvil 0.12 or older).
- AB-45 as a detector of worker engines: it checks autobahn's own test
  suite, not dispatched workers.

## Left to do

- Owner review of `docs/inference-gateway.md` and answers to its open
  questions.
- File the implementation tasks listed in the design, in its order, after
  the review.
