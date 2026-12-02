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
- Rack engines as SystemsLab `anvil-vm` experiments, gated on a measurement
  spike (task 6 in the design).
- Header tagging (`X-Autobahn-Job`, `X-Autobahn-Task`), SQLite request rows,
  Prometheus `/metrics`, a `report` command.
- Detection: post-job sweep for processes carrying `AUTOBAHN_WORKER=<id>`
  (needs AB-48), an unmanaged-engine detector in `engined`, and a prompt line.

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
not provided, or not verified, with its source.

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
- Mac engines as SystemsLab jobs: a job makes the host exclusive, a cancel
  on a Mac does not stop the job's processes, and a sleeping Mac is dropped
  (local-lab `operations.md`). Reopen if SystemsLab on macOS gains process
  cleanup on cancel and non-exclusive jobs.
- Per-engine launchd plists: no guarantee beyond a supervised child of a
  launchd-managed `engined`. Reopen if `engined` restarts often.
- Per-job gateway keys: minting and revocation for no gain while every
  caller is the owner's process. Reopen when other people's agents call the
  gateway.
- AB-45 as a detector of worker engines: it checks autobahn's own test
  suite, not dispatched workers.

## Left to do

- Owner review of `docs/inference-gateway.md` and answers to its open
  questions.
- File the implementation tasks listed in the design, in its order, after
  the review.
