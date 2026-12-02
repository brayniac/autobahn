# Inference gateway and on-demand engines

Status: design, for the owner's review (AB-34). Nothing here is
implemented. The implementation tasks in the last section are proposals and
are not filed.

## Problem

Agents start inference servers themselves, and nothing tracks or stops them.
Two were seen on the MacBook on 2026-12-02 (AB-34 task body):

- A Qwen3.8-27B q8_0 llama-server on 127.0.0.1:8081. An interactive Claude
  session started it with `nohup` on 2026-11-28. `ps` on 2026-12-02 shows its
  parent is still that session's `bash -c` wrapper (pid 71180, elapsed 3 days
  23 h). It does not survive a reboot.
- A Qwen3-0.6B BF16 llama-server on :9931, started by a dispatched worker
  (job 6b104eb5-35132-0) with `--ctx-size 163840 --parallel 4`. It used about
  20 GB RSS and had ppid 1 after the worker exited. Someone killed it by hand.

Dispatch already kills the worker's process group when a job ends
(`crates/autobahn-client/src/dispatch.rs:643` starts the worker with
`process_group(0)`, and `kill_group` at `dispatch.rs:1722-1731` sends SIGKILL
to the group). The AB-48 design says a process that leaves the group with
`setsid` or `setpgid` is not killed (`docs/design.md` on `task/ab-48`, "Each
worker runs as its own process group"). The AB-48 design also records that
on main `kill_group` runs only from the job's `supervise` task, so if the MCP
process that owns the job exits, the worker's group is not killed ("Current
behaviour"). The 0.6B server outlived its job by one of three routes: it left
the group, it was started outside it, or the owning MCP process exited before
the job ended. Which one is not known.

## Scope

The gateway serves callers that can use an OpenAI-compatible endpoint:

- pi and other local-model workers (`billing = "local"`);
- API-billed workers;
- agents and tools that need a model as a tool: benchmarks, evals, and the
  review panel's matching (AB-59).

Claude Code on a subscription is out of scope. Pointing it at a gateway
switches it to API billing, and dispatch drops every `*_BASE_URL`,
`*_API_KEY`, `*_AUTH_TOKEN` and `ANTHROPIC_*` variable from non-API workers
(`crates/autobahn-client/src/config.rs:56-68`, applied in `worker_env` at
`dispatch.rs:290-297`).

The gateway does not go inside autobahn-server. The server stores state only,
holds no vendor credentials and runs on a small VM (`fleet/hosts/autobahn.toml`
in brayniac/infra).

## Recommendation

1. Write a small Rust service, `autobahn-gateway`, in this repository. One
   binary has two roles: `gateway` (the OpenAI-compatible proxy, the engine
   manager and the request log) and `engined` (a per-host agent that starts
   and stops engine processes on its host). Do not deploy LiteLLM.
2. Run both roles on the MacBook first, each as a launchd LaunchAgent, with
   the gateway listening on loopback. Move the `gateway` role to a VM on delta
   only when callers off the Mac need it (open question 1).
3. Callers name a logical model in the request. The gateway reuses a running
   engine that serves that model with enough context, or starts one. Engines
   are shared, reference-counted by in-flight requests and explicit leases,
   and stopped after an idle timeout.
4. On the Mac, admission is by a byte budget. An engine that does not fit
   evicts idle engines; if it still does not fit, the request waits up to the
   caller's limit, then goes to the next backend that can serve it now, or
   is refused with 503 and `Retry-After`.
5. The gateway sends nothing to a waiting caller until an engine slot is
   free, and holds a request at most 240 s before an engine slot takes it,
   which is under pi's 300 s HTTP idle timeout. Requests that exceed an
   engine's slots wait in the gateway, not in the engine. Only leases start
   rack engines; requests do not wait for them.
6. A rack engine on an RTX 4090 is a SystemsLab experiment running one
   `anvil-vm` guest that serves the model and exits by itself when the
   gateway stops sending it heartbeats. Build it only after a measurement
   spike (task 6). The guest's `auto:` address is reached at L2 on the rack's
   data network, so the gateway's host must be on that network with an
   address added in the subnet: the Mac when it is at home (it had
   `10.0.129.125/8` and `10.1.0.11/8` on 2026-12-02, the same `10.0.0.0/8`
   the guests use), or a delta VM. Whether either works, whether cancel stops
   a running experiment, and the cost to rack-ci are not verified.
7. Requests carry `X-Autobahn-Job` and `X-Autobahn-Task` headers. The gateway
   stores one row per request in SQLite and exports Prometheus counters.
8. Detect stray engines in two places: the dispatch supervisor sweeps for
   processes that carry the job's `AUTOBAHN_WORKER` environment entry after
   the job, and `engined` reports any engine process on the Mac that it did
   not start. Add a line to the worker prompt as well. None of these prevents
   a determined process; they make a stray one visible and stop it.

The rest of this document answers the seven questions in order.

## 1. Gateway: LiteLLM or a thin Rust proxy

Recommendation: a thin Rust proxy.

What the gateway has to do, in order of how much code it is:

1. Start, share and stop engines on two kinds of host (the Mac and a
   SystemsLab job). No off-the-shelf proxy below does this across hosts, so
   this part is written regardless of the proxy chosen.
2. Proxy `/v1/chat/completions` and `/v1/completions`, streaming and not,
   and `/v1/models`.
3. Record per request: caller, job, task, logical model, backend, engine,
   time to first token, total time, prompt, cached and completion tokens,
   HTTP status and error class.

Measurements the proxy takes itself:

- Time to first token: from receiving the request to forwarding the first
  SSE `data:` event that carries content. This includes queueing in the
  gateway and engine cold start, which is what a caller waits for. Engine
  start time is stored separately so the two can be told apart.
- Token counts: from the response's `usage` object. For streaming requests
  the gateway sets `stream_options.include_usage = true` on the upstream
  request if the caller did not, and drops the extra usage-only chunk if the
  caller did not ask for it. llama.cpp's server source handles
  `stream_options.include_usage` (a reviewer's reading of
  `tools/server/server-schema.cpp` and `server-task.cpp`); it has not been
  run against b10502. Its final streamed chunk also carries a `timings`
  object, which is the fallback.
- Keepalive: the gateway forwards every SSE line from the engine unchanged,
  comment lines included, except the usage-only chunk it added. llama-server
  sends response headers when a slot starts a request and then a comment
  line whenever the stream has been silent for `--sse-ping-interval` seconds
  (default 30, b10502 `--help`). A long prefill sends no `data:` event for
  minutes when the prompt is not in the slot's cache, which happens when
  callers share a `parallel = 1` engine and evict each other's prefix.
  Derived, not observed: the :8081 engine's context high watermark is
  50,903 tokens (`llamacpp:n_tokens_max`, which counts cached and generated
  tokens, not one prompt), and at its average prefill rate of about 151
  tokens/s (643,019 uncached prompt tokens in 4,246.5 s) re-prefilling a
  context that size from scratch takes about 337 s. Most pi turns are
  served largely from the cache (7.95e6 cached against 643,019 uncached
  prompt tokens on that engine), so this is the cache-miss case, not a
  typical turn. pi's 300 s idle timeout
  covers the body too ("header and body idle timeout", pi
  `docs/settings.md`, line 126), so dropping the pings would fail such a
  turn. A request body may set `sse_ping_interval`; the gateway removes that
  field so callers cannot turn the pings off.
- Errors: upstream connect failure, upstream 4xx/5xx, timeout, client
  disconnect, and gateway refusals (budget, auth), each a separate class.

LiteLLM proxy was considered and is ruled out:

- It does not start or stop engines, so item 1 is still written.
- Whether its Prometheus metrics need an enterprise licence is not settled.
  LiteLLM's Prometheus page (docs.litellm.ai/docs/proxy/prometheus) shows no
  licence note in the excerpt read; a mirrored copy of its `prometheus.py`
  checks `premium_user` and logs that Prometheus metrics are an enterprise
  feature. I did not read the current source.
- Its virtual keys and spend logs need a Postgres database, which is another
  service to run.
- Its PyPI package was published with a credential stealer twice in 2026:
  versions 1.82.7 and 1.82.8 on 2026-03-24 (LiteLLM's own advisory,
  docs.litellm.ai/blog/security-update-march-2026), and 1.107.0 on
  2026-10-21 (reported by StepSecurity,
  stepsecurity.io/blog/litellm-1-107-0-compromised-pypi-backdoored-wheels-credential-stealer,
  and Cloudsmith, cloudsmith.com/blog/litellm-1-107-0-compromised-on-pypi;
  I did not look for an advisory from LiteLLM for it). The gateway would hold the
  hosted-API key, so a compromised release would expose it.
- What it would add is translation between provider APIs. The design uses
  one hosted fallback at most, and OpenAI-compatible hosted endpoints accept
  the same request, so translation is not needed now.

Reopen condition: the gateway needs more than two hosted providers with
non-OpenAI request formats.

llama-server's router mode was considered for the Mac and is ruled out as
the manager, but kept as a possible engine. The installed b10502 has
`--models-dir`, `--models-preset`, `--models-max N` ("maximum number of
models to load simultaneously", default 4), `--models-autoload` and
`--sleep-idle-seconds` (`llama-server --help`). It limits by model count, not
bytes, serves only its own host, and does not tag requests. What it does when
`--models-max` forces an unload while another model has a request in flight
is not checked. Reopen condition: the rack engine is dropped (task 6 no-go)
and a count limit of 1 is acceptable on the Mac.

llama-swap (a Go proxy that starts llama-server per model) was not checked
for this design; I know of it but did not read its current documentation. It
has the same single-host limit.

## 2. Placement, authentication and configuration

### Where it runs

Phase 1: the MacBook. `gateway` and `engined` each run as a LaunchAgent in
the GUI domain, the same domain as the systemslab agent on this Mac
(`fleet/hosts/macbook.toml`, `services`). The gateway listens on
`127.0.0.1:8090`; engines listen on loopback ports it assigns.

Reasons:

- The callers today are on the Mac: dispatch runs workers on the Mac, and
  interactive agents run there.
- The only engine today is on the Mac. With the gateway on the Mac, Mac
  engines never listen on a network interface.
- The Mac changes networks and address (`fleet/hosts/macbook.toml`, header
  comment: a DHCP change on 2026-09-16 took both Macs out of SystemsLab's host
  list). A gateway on delta would lose its Mac engines whenever the laptop
  leaves the home network.

Later: when a caller off the Mac needs the gateway (a SystemsLab benchmark
job, macstudio), run the `gateway` role in its own small VM on delta, declared
in brayniac/infra like the autobahn VM, and keep `engined` on the Mac. It does
not go on the autobahn VM, because the gateway holds the hosted-API key and
that VM holds no vendor credentials. delta's free memory for VMs is limited:
its hugepage pool is 48 GiB, of which the resident VMs hold 24
(local-lab `vm.md`, section 1). A gateway needs well under 1 GiB.

### Authentication

Bearer tokens from a file the gateway reads at start
(`~/.config/autobahn/gateway/tokens.toml`): one token per caller class, each
with a name (`dispatch`, `owner`, `bench`) and an allowed set of placements
(for example `bench` may use the rack, `dispatch` may not use hosted APIs).
On loopback this guards against other local users and mistakes, not against
the owner's own processes. Per-job tokens were considered; see section 4.

The token reaches a pi worker through pi's `models.json`, which interpolates
`$NAME` or `${NAME}` from the environment in `apiKey` and header values (pi
1.5.0 `docs/models.md`, line 65). The variable's name must not match
`is_billing_var` (`config.rs:56-68`), or dispatch drops it for a non-API
worker. `AUTOBAHN_GATEWAY_TOKEN` passes; `GATEWAY_API_KEY` and
`GATEWAY_AUTH_TOKEN` do not. Dispatch sets it for workers with
`gateway = true` (next section); it is not listed in the worker's `env`.

### How callers find it

- pi workers: a provider in `~/.pi/agent/models.json` with
  `"baseUrl": "http://127.0.0.1:8090/v1"`, `"apiKey": "${AUTOBAHN_GATEWAY_TOKEN}"`
  and the tagging headers below, plus `X-Autobahn-Max-Wait: 240` so a pi
  worker waits the longest the gateway allows. Provider-level `headers` in `models.json`
  are documented (pi `docs/custom-provider.md`, line 12); I have not tested
  them with pi 1.5.0.
- Dispatched workers: client.toml gets a `[gateway]` table with `url` and
  `token_file` (a path, read when a job starts), and a per-worker
  `gateway = true`. For such a worker, dispatch sets `AUTOBAHN_GATEWAY_URL`
  and `AUTOBAHN_GATEWAY_TOKEN` itself, after the allowlist, the way it sets
  `AUTOBAHN_WORKER` (`dispatch.rs:635`). A file is used because both
  other routes read the dispatching MCP process's own environment: a name in
  the worker's `env` (`worker_env`, `dispatch.rs:290-297`) and a
  `token_env`-style setting (`resolve_token`, `config.rs:284-296`). Either
  would require the token in every session that runs autobahn-client. pi-local sets `gateway = true`; a Claude worker that needs
  a model as a tool can too. The pi model name stays a pi provider/model id
  (`local-mac/qwen3.8-27b` today; `gateway/qwen3.8-27b` after the cutover).
- Ad-hoc agents and tools: `AUTOBAHN_GATEWAY_URL` and `AUTOBAHN_GATEWAY_TOKEN`
  in the person's shell, and a "Using the gateway" section in `docs/agents.md`.
  A tool that only reads `OPENAI_BASE_URL` can be given it per command; that
  is a billing variable for dispatch purposes and stays out of worker
  environments.

## 3. On-demand engines

### Request flow

1. A request arrives with `model` set to a logical model name, for example
   `qwen3.8-27b`, and optionally `X-Autobahn-Min-Context: 65536`. Without the
   header the minimum context is the model's configured default.
2. The gateway looks for a ready engine serving that logical model with
   per-slot context at least the minimum and a free slot. If there is one,
   the request goes there.
3. Otherwise the request waits, under the limits in "Cold start and how
   callers wait", for a slot on a ready engine that fits or for a Mac
   engine that fits to finish starting (section 5, "Selection", gives the
   order).
4. If no engine fits, the gateway picks a placement (section 5) and asks that
   host's engine runner to start one. A request waits only for a Mac start; a rack
   start is too slow to wait on, so requests never start one; only a lease
   does (below).
5. Explicit leases are for callers that want an engine held across requests
   (a benchmark, or an agent warming an engine before a run):
   `POST /gateway/v1/leases {model, min_context, placement?, ttl_s}` returns a
   lease id and the engine's state; `POST /gateway/v1/leases/{id}/renew` and
   `DELETE /gateway/v1/leases/{id}`. A lease on a rack backend is how a rack
   engine is started; `GET /gateway/v1/leases/{id}` reports when it is ready.
   Inference still goes through the gateway
   (`/v1/chat/completions`), so every request is recorded. The gateway never
   hands out an engine's own address.

### Engine identity and sharing

An engine is keyed by (host, engine kind and version, model file,
`ctx_per_slot`, `parallel`, extra flags). One engine per key per host. Every
caller whose request fits shares it.

A request fits an engine when the logical model matches and the engine's
per-slot context is at least the request's minimum. The gateway configures
engines by per-slot context, computes `--ctx-size = ctx_per_slot * parallel`,
and passes `--no-kv-unified`, so each slot gets its share of the context.
With the unified KV buffer, which llama-server b10502 enables by default when
the slot count is auto (`llama-server --help`, `--kv-unified`), slots share
one buffer and a slot's usable context depends on the others.

Reference count = in-flight requests + live leases. A lease that is not
renewed before its TTL ends is dropped.

The gateway tracks each engine's free slots (`parallel` minus requests it
has forwarded and not finished) and forwards a request only to a free slot.
Requests beyond that wait in the gateway's FIFO queue for the engine, under
the same wait limit as an engine start (next sections). They are not left to
queue inside llama-server, because llama-server sends response headers only
when a slot starts the request, and that wait would not count against the
gateway's limit. With `parallel = 1` and decode at about 11 tokens/s (the
:8081 average, section 6), a 3,000-token answer holds the slot for about 270
s, so a second caller queued inside llama-server would hit pi's 300 s
timeout. The gateway does not start a second engine of the same key on the
same host; a model that needs more concurrency is configured with a larger
`parallel`.

### Gateway and `engined` state across restarts

The gateway keeps leases, rack experiment ids and each rack engine's last
heartbeat time in its SQLite database. It
does not persist in-flight counts, which a restart makes wrong; they start
at zero. `engined` owns the Mac engines and answers `GET /engines` with each
engine's key, port, pid and reservation.

On gateway start, it reloads leases (each keeps its remaining TTL), lists
`engined`'s engines and adopts those whose key matches its config, and asks
`engined` to stop the rest. For each rack engine it has an experiment id
for, it resumes heartbeats only if a live lease holds that engine, the
engine still answers with its alias, and the routing cutoff (idle limit
minus 90 s after the stored last heartbeat) has not passed; otherwise it
forgets the engine and lets the watchdog end it. A live lease whose rack
engine is gone (forgotten, ended, or unreachable because the Mac left home)
is marked `engine_lost`, and the gateway submits a new rack engine for it.
The lease holder sees the state change when it polls the lease. Requests in flight when the gateway stopped are
lost; their rows are marked `gateway_restart`.

On `engined` start, `engined` kills every engine it had recorded (section 3,
"Where an engine runs"). The gateway sees the engines gone, keeps the leases
on them, and restarts an engine for each live lease, subject to the budget.

### Idle timeout

When an engine's reference count reaches zero, an idle timer starts
(default 15 minutes, per logical model in the config). A new request or lease
cancels it. At expiry the gateway stops the engine. A rack engine is
different: once its reference count is zero the gateway stops heartbeats,
and the engine is unusable from 90 s before its watchdog limit (proposed 5
minutes after the last heartbeat; section 3, rack engines). A request or
lease after that point does not revive it; a new lease starts a new rack
engine.

### Where an engine runs

On the Mac, `engined` starts engines as its own child processes, each in
its own process group, with stdout and stderr to a per-engine log under
`~/.local/state/autobahn/engines/<engine-id>/`. `engined` itself is a
LaunchAgent with `KeepAlive`, so launchd restarts it. It records each
engine's pid, start time and command line in a state file; on start it kills
any recorded engine whose pid and start time still match, so a crash of
`engined` does not leave engines behind. This is the same recovery rule as
the AB-48 supervisor (match pid and start time before killing).

Per-engine launchd jobs (one plist per engine) were considered. They add
plist generation and `launchctl bootstrap`/`bootout` calls for no extra
guarantee over a supervised child, given `engined` is under launchd. Reopen
condition: `engined` restarts turn out to be frequent enough that restarting
engines with it costs real cold starts.

Running Mac engines as SystemsLab jobs on `macbook` is ruled out:

- A SystemsLab job makes its host exclusive (local-lab `SKILL.md`, "a job is
  what makes a host exclusive to it"), so an engine would block every other
  `macbook` job (slipway bench targets and llama-history select on that tag,
  `fleet/hosts/macbook.toml`).
- On the Macs, cancelling a job does not stop the processes it started
  (local-lab `operations.md`, "Cancelling a job does not stop what it
  started").
- A Mac that sleeps is dropped by the server while its job keeps running
  (same file).

On the rack, an engine is a SystemsLab experiment; see "Rack engines as
SystemsLab jobs" below.

### Memory budgeting on the Mac

The MacBook has 128 GiB (`sysctl hw.memsize` = 137438953472) and
`iogpu.wired_limit_mb` is 0, the macOS default (`fleet/hosts/macbook.toml`
keeps it there because a person works at this Mac).

`engined` has a configured budget for all engines together (proposed 72
GiB; open question 3). Each engine's reservation is:

- weights: the model file size (Qwen3.8-27B q8_0 is 29,047,084,288 bytes,
  `ls -l` on 2026-12-02). Two engines of the same file share the page cache,
  so the weights are counted once per file per host;
- non-weight memory: the larger of an estimate and a measurement. The
  estimate is the KV cache, `2 * n_layer * n_head_kv * head_dim *
  bytes_per_element * ctx_size` from the GGUF metadata and the cache type,
  plus a margin for compute buffers (proposed 10%). It overestimates models
  where only some layers keep a KV cache (hybrid or sliding-window models).
  The measurement is the process's peak physical footprint
  (`proc_pid_rusage`, `ri_lifetime_max_phys_footprint`, which only grows),
  read before each admission decision.

The footprint does not include the mmapped weights. For the :8081 engine on
2026-12-02, `footprint -p 71185` reported 12 GB with a 17 GB peak while the
weights file is 29.0 GB and RSS was about 3.7 GB, so footprint corrects only
the non-weight term. The 0.6B case shows why the non-weight term matters: the
weights are under 2 GB at BF16, and the process used about 20 GB at
`--ctx-size 163840`.

Memory used by others counts against the budget: for each unmanaged engine
(section 7c), including a llama-server a SystemsLab job on `macbook`
started, `engined` subtracts its weights plus its peak footprint. For a
llama.cpp engine the weights are the size of the `-m`/`--model` file on its
command line; footprint alone would count a 29 GB q8_0 engine as 12-17 GB.
For an engine whose model argument is not a local file (a Hugging Face id
for vLLM or `mlx_lm`), only the peak footprint counts: MLX weights are
already in the footprint, and adding a size would count them twice. Whether gateway engines should also stop
while a SystemsLab job runs on `macbook`, so they do not disturb a
measurement there, is open question 9.

Admission when an engine is needed:

1. If it fits in the budget now, start it.
2. Otherwise stop idle engines (reference count zero), least recently used
   first, until it fits. An engine with an in-flight request or a live lease
   is never stopped for this.
3. If it still does not fit, the request waits in a FIFO queue for that
   host, up to the caller's wait limit (next section), then gets 503 with
   `Retry-After` and a JSON body naming the engines holding the budget.
4. An engine whose reservation alone exceeds the budget is refused at once
   with 400.

### Cold start and how callers wait

Measured once: the :8081 engine logged `model loaded` 9.4 s after start
(`~/.local/state/autobahn/llama/llama-server.log`, line 26). Whether the
file was in the page cache then is not known. A rack engine's cold start is
not measured; its parts are the SystemsLab queue wait, guest creation (22-31
s create-to-reachable, local-lab `recipes.md`, "Numbers to budget with"),
copying the weights into the guest, and the load.

The gateway sends no byte of the response, not even headers, until an
engine has been chosen and is ready. Sending anything earlier would commit
the response to status 200 and rule out both the 503 and a switch to another
backend (section 5).

The limit on the wait follows from pi's HTTP idle timeout, `httpIdleTimeoutMs`,
300,000 ms by default (pi 1.5.0 `docs/settings.md`, line 126; the provider
request timeout defaults to it, line 132). A pi request that receives no
bytes for 300 s fails. So:

- The caller's limit is `X-Autobahn-Max-Wait` in seconds, default 120,
  capped at 240. It covers the whole time before an engine slot takes the
  request: a Mac engine start (9.4 s measured once, above), the Mac budget
  queue and the engine's slot queue.
- A request never starts a rack engine or waits for one to start. With no ready engine
  that fits, it goes to another backend that can serve it now, or gets 503
  with `Retry-After` and a body saying a lease starts the rack engine. A
  caller that wants the rack engine takes a lease and polls it until the
  engine is ready.
- The limit applies until response headers. A non-streaming request gets
  its headers only when generation ends, so a long non-streaming generation
  can pass a client's idle timeout after the gateway has forwarded it; pi
  streams, and non-streaming callers set their own timeout.
- `X-Autobahn-Max-Wait: 0` gets 503 at once if no ready engine fits; the
  start it triggered continues.

Each response carries `X-Autobahn-Engine-Start-Ms` when the request waited
for a start.

### Rack engines as SystemsLab jobs

What SystemsLab provides, checked against the SystemsLab guides
(`docs/guides/*.md` in the systemslab repository at ce1e87690, 2026-11-25:
the source of `read_guide`, which returned 403 from both the MCP server and
`systemslab mcp` in this session) and the rack's own docs (local-lab skill
references; infra `docs/guides/vm-jobs.md` at ef98c91):

| Capability the design needs | Status | Source |
| --- | --- | --- |
| A job runs on a host with a 4090 | Documented. Tag `rtx4090` (hv01, hv02), in an `anvil-vm` guest with a `-gpu-cu12` or `-gpu-cu13` image | `systemslab host list` (2026-12-02); local-lab `vm.md` table, rows "GPU, CUDA 12/13" |
| An engine in a guest, with weights fetched in the job | Documented: `packages = ["slipway", "llama-server=10502-1"]`, `slipway pull` of a GGUF, llama-server with `-ngl 99`. Measured once by infra on the older `debian-13-gpu` image: 807,690,368 bytes pulled in 7.5 s (about 860 Mb/s, the 1 GbE bridge nearly saturated), healthy 2 s after start. At that rate a 16-17 GB 4-bit 27B takes about 2.5-3 minutes to pull on every cold start | infra `vm-jobs.md`, "A worked example: serving a model"; fixture `docs/fixtures/2026-09-08-llama-server-in-a-job.txt`, lines 15, 24-25, 41-45 |
| A job keeps running while it serves | Documented. A job ends after its last foreground step and kills its background processes, so a background `anvil-vm` step needs a later foreground step that blocks | systemslab `job-environment.md`, "How steps run"; local-lab `vm.md`, section 3 |
| A caller outside the experiment can compute the endpoint | Documented. `data_address = "auto:N"` gives the guest host N of a /24 in 172.24.0.0/13 chosen by the 32-bit FNV-1a hash of the experiment id, mod 2048 (172.31.0.0/24 replaced by 172.31.1.0/24); `host-setup/data-subnet` in infra computes it. `<JOB>_ADDR` and `*.systemslab.internal` exist only inside the experiment | infra `vm-jobs.md`, `data_address` row and "Two guests that need to talk to each other"; systemslab `connecting-jobs.md` |
| The gateway can reach an `auto:` guest address | Not verified. `auto:` subnets are reached at L2 on the data network's broadcast domain: a bare-metal job joins by adding an address in the subnet to its data interface (`ip addr add "$NET.<host>/24"`). Nothing described routes 172.24.0.0/13. The Mac at home has addresses in `10.0.0.0/8` (`ifconfig`, 2026-12-02), the network guests take DHCP leases on, so it may be on that broadcast domain and could add an alias the same way; away from home it cannot. A delta VM needs an interface on the data network | infra `vm-jobs.md`, "Two guests that need to talk to each other" (the bare-metal paragraph and the broadcast-domain note) |
| Stopping a running engine by cancelling the experiment | Sources conflict. local-lab `vm.md` section 7 says cancel "applies to queued experiments, so it no-ops on anything already scheduled", and `systemslab experiment cancel --help` says "Cancel a queued experiment". infra `vm-jobs.md` says systemslab cancels a job by signalling the action's process group and the action tears the guest down on SIGTERM. local-lab `vm.md` section 3 says a cancel ends a run whose `anvil-vm` step is `background = true` and the runner waits in a later step, and that a job whose only step is `anvil-vm` "has its runner buried inside that step for the whole run, so nothing can interrupt it" | local-lab `vm.md`, sections 3 and 7; infra `vm-jobs.md`, "Teardown is guaranteed"; CLI 169.0.0 help |
| Lifetime limit | The agent's `experiment_timeout` caps every job and defaults to 12 h. hv01 and hv02 declare no value in brayniac/infra, so 12 h is assumed and not checked on the hosts. The MacBook sets 48 h | local-lab `operations.md`; `fleet/hosts/macbook.toml`; `fleet/hosts/hv0{1,2}.toml` (no entry) |
| Listing queued experiments and the tags they need | Partly. `systemslab queue` prints id, name, state, created-at, run, priority and job names, not tags. The tags are in each experiment's spec, which the gateway would fetch per queued experiment (the systemslab MCP has `get_experiment_spec`); not tried | `systemslab queue --help` (CLI 169.0.0) |
| Engine job does not starve CI | Not provided. Priority orders the queue; no preemption is described. A running engine holds its hypervisor until it ends | infra `docs/guides/priorities.md` |

So SystemsLab can run a long-lived engine today. The gaps are reachability
from wherever the gateway runs, a reliable stop, and contention with
rack-ci. If reachability works as the sources describe (not verified), the
gateway's host adds an address in each rack engine's `auto:` subnet on its
data-network interface and removes it when the engine ends. That needs root
(`ifconfig <if> alias` on macOS) or `CAP_NET_ADMIN` on Linux, which the
gateway, a user LaunchAgent, does not have; a small privileged helper (a
LaunchDaemon on the Mac) that adds and removes only addresses in
172.24.0.0/13 is the proposed route. A Mac gateway can serve rack engines
only while at home. The Mac has two `/8` interfaces (`en0` 10.0.129.125 and
`en11` 10.1.0.11); task 6 records which is on the rack's broadcast domain
(open question 1).

The job shape is the one local-lab `vm.md` section 3 gives for a long-lived
guest whose run must be cancellable:

- The job's tags are `["hypervisor", "x86_64", "rtx4090"]`. They select the
  host; the `anvil-vm` step's own `tags` parameter only tags the instance
  (infra `vm-jobs.md` parameter table; local-lab `spec-template.toml`). On
  hv03, `gpu = true` does not fail and the guest boots without a GPU
  (local-lab `vm.md` section 1), so `rtx4090` must be a job tag.
- step 1: `anvil-vm`, `mode = "run"`, `background = true`, `gpu = true`,
  `shape = "auto.g"`, image `debian-13-6.12-gpu-cu13`, `slots = 1`,
  `packages = ["slipway", "llama-server=10502-1"]`, `data_address = "auto:1"`,
  `payload_timeout` just under the agent's `experiment_timeout`. With
  `slots = 1` the guest's control address is fixed per host by its slot; how
  a later shell step reads the slot is not checked: `.anvil-vm.json` is
  documented as written by `mode = "start"`, not `run` (infra `vm-jobs.md`).
  Task 6 checks it; if a `run` step leaves no record, the job uses `start`,
  `exec` with `detach = true`, and `stop` instead.
- Secrets: the llama-server key and the listener secret are generated by the
  gateway per engine and passed as spec parameters. Anyone who can read the
  experiment's spec can read them; they guard a single engine for its life,
  and the engine serves no data beyond what callers send it.
- The payload pulls the weights with `slipway pull`, starts llama-server
  bound to the `auto:1` address with `--alias <engine id>` and `--api-key`,
  and starts a listener bound to `0.0.0.0` on a second port, also requiring
  a shared secret because the data network is shared. The listener has two
  paths: `POST /heartbeat`, which records the time, and `GET /alive`, which
  records nothing and answers while llama-server is running. The gpu-cu13
  images carry `python3` (infra `vm-jobs.md`, which lists `python3-venv` and
  `python3-dev` in them), so the listener can be a short Python script. The
  payload records both pids and sets a trap that kills both on exit. It then
  runs a watchdog in the foreground. Its idle clock starts when the watchdog
  starts, so an engine that never receives a heartbeat also ends. When no
  heartbeat has arrived for the idle limit, or a lifetime limit passes, it kills llama-server and the
  listener and exits 0. No process outlives the payload, which local-lab
  `vm.md` section 2 requires: a background process left running holds the
  ssh channel open until `payload_timeout`. The payload's exit ends step 1
  and anvil-vm destroys the guest.
- step 2: a foreground `shell` step on the host. It waits up to 15 minutes
  for the first answer from `GET /alive` on the guest's control address
  (`192.168.254.(10 + slot)`, infra `vm-jobs.md`, "What the guest looks
  like"), covering boot, package install and the weight pull. Then it polls
  every 30 s with a 5 s connect timeout and exits 0 after three consecutive
  failures. The script runs with `set +e`, because systemslab prepends
  `set -xe` to bash steps (systemslab `job-environment.md`, "How steps run")
  and a failed poll during boot would otherwise end the job. If no answer
  comes within 15 minutes it exits 1, which fails the job and tears the
  guest down. Its polls never
  touch the heartbeat path, so they do not keep the engine alive. This keeps
  the job alive while the guest serves and leaves the runner free to act on
  a cancel.
- step 3: `sleep 20`, for teardown room (local-lab `vm.md`, section 3).

From the watchdog firing to the end of the job takes up to about 2 minutes:
step 2's three failed polls (60-90 s, plus up to 5 s each to time out), then
step 3's 20 s and the guest teardown. Acceptance criteria below allow the
idle limit plus 150 s.

The gateway sends a heartbeat every 60 s while the engine's reference count
(in-flight requests plus leases) is above zero, and one at once whenever the
count goes from zero to one. It stops routing new requests to the engine
once the time since its last heartbeat reaches the idle limit minus 90 s,
and sends a heartbeat before routing if one is due, so the watchdog never
ends an engine that a request is about to reach. So a lease holds the engine
with no traffic, and an engine whose gateway has gone away ends after the
idle limit.

The gateway computes the engine's address from the experiment id and polls
`/v1/models` there until it answers with the engine id as the model alias,
then routes to it. Checking the alias guards against the `auto:` subnet of
another running experiment, which two experiments share with probability
about 1 in 2,000 (infra `vm-jobs.md`, "Two guests that need to talk to each
other"). Ending an engine does not depend on cancel: the gateway stops
heartbeats, and the watchdog ends the job after the idle limit (proposed 5
minutes). The gateway also tries `systemslab experiment cancel`; task 6
records whether that ends a running experiment. Before the lifetime limit the gateway starts a
replacement if the engine is still in use, and stops routing to the old one.

Contention: hv01 and hv02 carry `ci-x86` (`systemslab host list`), and gating
CI that needs a GPU runs at priority 320 (`priorities.md`). An engine holds a
whole hypervisor. Proposed: submit the engine at `-100` ("above backfill"),
so it never jumps ahead of CI or benchmarks. While a rack engine is up, the
gateway reads `systemslab queue` every minute; when an experiment the
gateway did not submit, at priority -100 or above, has waited 10 minutes and
could run on that host, the
gateway stops routing new requests to the engine and, once in-flight
requests finish, stops heartbeats regardless of leases; the watchdog then
ends it after the idle limit. Lease holders see the lease end with reason
`yielded`. This depends on
fetching the specs of queued experiments to read their tags (row above).
Open question 4.

Whether a 27B model fits a 4090 depends on the context. The q8_0 file (29.0
GB) does not fit 24 GB at any context. A 4-bit quantization of the same
model is roughly 16-17 GB of weights (derived from parameter count and bits
per weight, not measured). The Mac engine's non-weight footprint is 12 GB at
65,536 tokens of context (above), so a 4-bit 27B at that context would likely
not fit; at 16,384 or 32,768 tokens it might. Task 6 measures the largest
context that fits. Running a different quantization on the rack than on the
Mac makes them different logical models (section 5).

## 4. Request tagging

Recommendation: headers.

- `X-Autobahn-Job: <dispatch job id>`
- `X-Autobahn-Task: <task ref>`, for example `AB-34`
- `X-Autobahn-Caller: <free text>` for ad-hoc tools

Dispatch already sets `AUTOBAHN_WORKER` to the job id in every worker's
environment, after the allowlist so it cannot be dropped
(`dispatch.rs:635`). Dispatch would also set `AUTOBAHN_TASK` to the task
ref. pi's `models.json` interpolates both into header values
(`"X-Autobahn-Job": "${AUTOBAHN_WORKER}"`; pi `docs/models.md`, line 65).
Neither name matches `is_billing_var`. `~/.pi/agent/models.json` is shared
with interactive pi sessions, where `AUTOBAHN_WORKER` is unset; what pi sends
for `${NAME}` when `NAME` is unset (an empty string, the literal text, or an
error) is not documented in the pages read. The `!command` form
(`"!printf %s \"${AUTOBAHN_WORKER:-}\""`) would send an empty value either way;
task 4 tests both forms.

The gateway stores the headers as given. A request without a job header is
recorded with an empty job.

Joining with attempts: the attempts table has no job id column
(`crates/autobahn-server/migrations/0003_training.sql`; the
`idempotency_key` column is added in `0004_attempt_idempotency.sql`). The
client's idempotency key starts with the job id (`format!("{id}-{nanos}")`,
`dispatch.rs:945-951`), so a join on that prefix works today, but depends on
a format nobody promised. Task 5 adds a `job_id` column to attempts. Attempts
already carry token usage read from the trajectory (`input_tokens`,
`output_tokens`, `cache_read_tokens`, `turns`;
`0005_attempt_usage.sql`), which task 5 compares with the gateway's sums for
the same job as a check on both.

Per-job keys were considered: dispatch mints a gateway key per job and
revokes it at job end. They cannot be spoofed by another caller and would let
the gateway end a job's leases when the job ends. They need a minting API,
storage and a revocation path, and every caller on this Mac is the owner's
own process, so spoofing is not the risk being managed. Reopen condition:
callers the owner does not run (another person's agents) use the gateway.

## 5. Backend selection and failover

### Configuration

A logical model lists the backends that serve it, in preference order:

```toml
[models."qwen3.8-27b"]
default_context = 65536
idle_timeout_s = 900

[[models."qwen3.8-27b".backends]]
kind = "mac"          # engined on this Mac
engine = "llama-server"
file = "~/models/llm/qwen3.8-27b/q8_0/Qwen3.8-27B-Q8_0.gguf"
parallel = 1
args = ["-ngl", "999", "-fa", "on", "--jinja", "--metrics"]
```

A rack backend (`kind = "systemslab"`, with tags, image and the weights'
source) or a hosted backend (`kind = "hosted"`, base URL and key) is another
entry. Every backend listed under one logical model must serve the same
weights at the same quantization. A 4-bit rack build of the same model is a
different logical model (`qwen3.8-27b-q4`).

The reason for that rule: the model name on a pi attempt is what training
export and review read (`attempts.model`, `0003_training.sql`). A gateway
that silently answered from a different model would make that field wrong.
Every response carries `X-Autobahn-Backend` and `X-Autobahn-Engine`, and the
request row records them.

### Selection

For a request for model M with minimum context C:

1. A ready engine that fits and has a free slot, on any backend the
   caller's token allows, in the model's backend order.
2. The Mac backend, if the model lists one and its admission succeeds now
   (after evicting idle engines).
3. Otherwise wait, up to the caller's wait limit, for whichever comes first:
   a free slot on any ready engine that fits (Mac or rack), a Mac engine
   that fits finishing its start, or Mac budget for a new engine.
4. After the wait limit, a hosted backend only if the caller's token allows
   it and the request carries `X-Autobahn-Allow-Hosted: 1`. Hosted calls are
   billed per token, so they are never the default.

A request never starts a rack engine (section 3); a rack engine serves
requests only through steps 1 and 3, once a lease has started it. A slot is
released when the upstream response ends, when the caller disconnects
(the gateway then closes the upstream connection), and on an upstream error.

A 503 is not final for pi: pi retries transient failures, `retry.maxRetries`
3 with a 2 s base delay by default (pi `docs/settings.md`, "Network and
retries"), so a busy gateway can hold a pi turn for up to four wait limits if pi
treats 503 as transient. Which statuses pi retries is not stated in that
table.

### Failover

A switch to the next backend happens only before the first byte of a
response has been sent to the caller:

- connection refused or reset by the engine, or its health check failing;
- the engine exits during start, or does not become healthy before the
  caller's wait limit (at most 240 s, section 3);
- admission refused and the caller's wait limit exhausted.

The gateway sends nothing to the caller while it waits (section 3), so
these switches are always possible. A Mac engine still starting when the
request gives up keeps starting until its own start timeout (300 s). A rack
engine is started only by a lease and has a start timeout of 900 s counted
from when its experiment leaves the SystemsLab queue. Queue time is
reported on the lease, not limited. If the lease is released or expires
while the experiment is still queued, the gateway cancels it; both sources
agree that cancel works on a queued experiment (local-lab `vm.md` section 7;
`systemslab experiment cancel --help`).

After the first byte, an upstream failure is passed to the caller as a
truncated stream or a 502; the gateway does not replay a request, because a
retry changes timing and cost in ways the caller did not choose. An engine
that fails twice in 10 minutes is marked failed and not restarted until the
owner clears it or 30 minutes pass.

## 6. Metrics

### What is recorded

Per request, one row in the gateway's SQLite database
(`~/.local/state/autobahn/gateway/requests.db`): time, caller token name,
job, task, logical model, backend, engine id, streamed or not, queue wait
ms, engine start ms (if it waited), time to first token ms, total ms, prompt
tokens, cached prompt tokens, completion tokens, HTTP status, error class.

Per engine, lifecycle events in the same database: requested, starting,
ready, idle, stopping, stopped, failed; with host, key, reservation,
measured footprint, the reason for a stop (idle, evicted, yielded to queue,
lifetime, failed) and for a rack engine the experiment id.

No prompt or completion text is stored. Trajectories already go to
autobahn-server with the attempt.

### Where it is exported

- `GET /metrics` on the gateway: Prometheus counters and histograms labelled
  by `model`, `backend` and `status` (not by job, which would make one
  series per job). Engine gauges: running engines, reserved and measured
  bytes, queue depth.
- The gateway also scrapes each llama-server's own `/metrics`
  (`--metrics` is on for :8081; it exposes `llamacpp:prompt_tokens_total`,
  `llamacpp:tokens_predicted_seconds_total`, `llamacpp:requests_deferred` and
  others, checked with `curl` on 2026-12-02) and re-exports them labelled by
  engine.
- `autobahn-gateway report --by job|task|model|backend --since <time>` prints
  tables from the SQLite rows. This is the first way to read the numbers.

### Where it is graphed

Nothing on the rack graphs Prometheus metrics today: brayniac/infra declares
no Prometheus, Grafana or VictoriaMetrics service (a search of
`fleet/` and `docs/guides/` on 2026-12-02 found none). Open question 5 asks
whether to add one. Until then, the `report` command and the per-attempt join
are the outputs.

Why this matters for pi-local: the :8081 engine's own counters since it
started show 19,432 s spent generating 213,644 tokens and 4,246 s on prompt
processing of 643,019 uncached tokens, with 7.95086e+06 prompt tokens served
from the cache (`curl 127.0.0.1:8081/metrics`, 2026-12-02). On that one
engine, decode time is about four and a half times prefill time. Which
backend would speed pi up depends on that split, so it should be measured per
backend before choosing one.

## 7. Enforcement

No control here stops a process from running `llama-server`; workers run as
the owner's user without a sandbox. The design detects stray engines, stops
them, and reports them where the reviewer of the attempt will see them.

### a. Worker prompt

Add to the worker prompt template: "Do not start an inference server
(llama-server, vLLM, ollama, mlx_lm.server, ferallm or any other). If the
task needs a model, use the gateway at `$AUTOBAHN_GATEWAY_URL`." This changes
the template version recorded on attempts (AB-42). It costs one line and
stops the cases where an agent did not know.

### b. Supervisor sweep after each job (AB-48)

After the worker's process group is killed, the supervisor lists every
process of the user (`proc_listpids(PROC_UID_ONLY, uid)` on macOS, every
`/proc/<pid>` owned by the user on Linux) and reads each one's environment
the way AB-48 specifies for recovery (`KERN_PROCARGS2` on macOS,
`/proc/<pid>/environ` on Linux; AB-48 design, "Killing the group"). AB-48's
own enumeration is limited to the worker's process group, so the user-wide
listing is new. A process whose environment has the entry
`AUTOBAHN_WORKER=<job id>` is a leftover. A process whose environment reads
as empty is treated as not matched. AB-48's recovery rule retries a round
when a non-zombie member returns an empty environment, which suits a
single group but not a user-wide listing, where every Apple platform binary
returns an empty one (below). When the supervisor itself is lost, AB-48's
recovery process kills only within the worker's group; task 1 has recovery
run the same user-wide sweep. The environment is inherited across
`setsid`, `setpgid` and double forks, so this finds processes that left the
group. For each leftover the supervisor records pid, command line and
listening TCP ports, sends SIGTERM, then SIGKILL after 5 s. The job result and
the handoff get a "Leftover processes" section listing them.

Shared daemons are excluded by an allowlist of executable names, starting
with `sccache`. The rustc wrapper is sccache (`~/.cargo/config.toml`), and
its server daemon detaches and keeps the environment of whichever process
started it; if a worker's build started it, killing it after the job would
break other jobs' builds that use it. An excluded process is listed in the
handoff but not killed.

During the job, the supervisor also checks every 30 s for a listening socket
owned by a marked process that is a known engine, kills it and logs it. A
known engine is matched on the executable name (`llama-server`, `ollama`,
`ferallm`) or on the command line (`vllm`, `mlx_lm.server`,
`sglang.launch_server`, which run as `python -m ...`). Only known engines are
killed during the job, because tests legitimately start servers:
`crates/autobahn-client/tests/dispatch.rs:50` binds a TCP listener.

What evades the sweep:

- a process started with a cleared environment (`env -i`);
- a process started by launchd (`launchctl submit`, `open`), which does not
  inherit the worker's environment;
- on macOS, an Apple platform binary (`/bin/sleep`, `/bin/sh`,
  `/usr/bin/git`): `KERN_PROCARGS2` returns its arguments but no environment
  on macOS 27.2 (AB-48 design, "Deviations in the implementation"). An
  inference engine is not a platform binary, but a `/bin/sh` wrapper left
  running is missed.

Section c catches engines among these on the Mac.

`engined` removes `AUTOBAHN_WORKER` from the environment of every engine it
starts. Otherwise a dispatched job that runs `engined` in its tests (task 3)
would have its test engines marked as the job's own, killed by the
supervisor mid-test and reported as origin `worker`.

### c. Unmanaged-engine detector in `engined`

Every 60 s, `engined` lists processes on the Mac that are known engines (same
matching as section b) and that it did not start, with their listening
ports, peak footprint and parent chain. It logs each one, exports a gauge
`gateway_unmanaged_engines` labelled by origin, and includes them in
`autobahn-gateway status`. The origin is `systemslab` when the process
descends from the systemslab agent (the MacBook is a SystemsLab runner, and
slipway bench targets and llama-history select on its `macbook` tag,
`fleet/hosts/macbook.toml`), `worker` when it carries an `AUTOBAHN_WORKER`
entry, and `other` otherwise. It never kills a `systemslab` process. It does
not kill the others by default, because the owner may be running one on
purpose; a config flag turns on killing `worker` and `other` processes after
a grace period. This catches the :8081 case, which an interactive session
started and which no dispatch check would see.

### d. AB-45

AB-45 checks for processes and worktrees left by autobahn's own test suite
(`test-support/hygiene.rs` on `task/ab-45`). It does not watch dispatched
workers, so it does not detect a worker's engine. Its `ps` parsing and
path-matching code may be reusable in section b; nothing else carries over.

### e. Migrating the :8081 server

1. Configure `qwen3.8-27b` in the gateway with the same command line the
   current server runs (above).
2. Stop the `nohup` server (pid 71185 on 2026-12-02) when no pi-local job is
   running. Do this before any request reaches the gateway, so the old
   server and an `engined` copy of the same 29 GB model are never loaded
   together.
3. Point the pi provider at the gateway and add the headers (task 4).
4. Send one pi request through the gateway; check that `engined` started the
   engine and the request row has the job and task.
5. Update the pi-local worker's `notes` in client.toml, which still say
   "llama-server on this Mac (port 8081)".

## Open questions for the owner

1. Placement: start with the gateway on the MacBook (recommended), or go
   straight to a VM on delta? The Mac start is smaller and keeps Mac engines
   on loopback; the delta VM is needed once rack jobs or macstudio call the
   gateway. Rack engines need the gateway's host on the rack's data network
   (section 3): a Mac gateway can use them only while at home.
2. Repository: is a new crate in this repository the right home, or should
   the gateway be its own repository?
3. Mac memory budget for engines: 72 GiB of 128 is proposed. What should
   stay free for the desktop and for builds?
4. Rack engines: is holding hv01 or hv02 for hours acceptable at all? If so,
   at which SystemsLab priority, and should an engine yield to queued work as
   proposed?
5. Graphs: add a Prometheus and Grafana (or VictoriaMetrics) VM, or rely on
   the `report` command and the attempt join for now?
6. Hosted fallback: which provider and key, if any, and which callers may
   use it?
7. Engines other than llama-server: should ferallm (whose providers already
   appear in `~/.pi/agent/models.json` on port 4242) or vLLM on the 4090 be
   engine kinds from the start, or later?
8. Should the unmanaged-engine detector kill `worker` and `other` engines by
   default after a grace period, or only report?
9. While a SystemsLab job runs on `macbook`, should `engined` stop idle
   gateway engines and refuse new ones, so a benchmark there is not
   disturbed? That would make the local model unavailable during Mac
   benchmarks.

## Proposed implementation tasks

In order. None is filed; the owner reviews this document first.

### 1. Detect and stop a worker's leftover processes

Depends on AB-48 being merged.

- After a job, the supervisor lists the user's processes, finds those with
  `AUTOBAHN_WORKER=<id>` in their environment, records them with listening
  ports, and kills them, except allowlisted shared daemons (section 7b). An
  empty environment counts as not matched. AB-48's recovery process runs
  the same sweep when the supervisor was lost.
- During a job, known engines (by executable name or command line) with a
  listening socket and the marker are killed and logged.
- The worker prompt gets the line in section 7a.

Acceptance criteria:

- A test helper binary built by the test suite (not an Apple platform
  binary, whose environment macOS does not return) calls `setsid()` itself,
  then sleeps. A test worker starts it and exits. After the job no helper is
  running and the job's handoff lists it. Mutation: disable the sweep; the
  test fails. (`setsid(1)` is not installed on macOS, and a `nohup` child stays
  in the worker's group, where the existing `killpg` already kills it, so
  neither tests the sweep.)
- The same helper started under the name `sccache` is listed and not killed.
- A test worker that starts a fake engine (the test helper, named
  `llama-server`, listening on a port) has it killed within 60 s while the
  job runs, and the job log names it.
- A helper started with `env -i` is not found; the test documents it.
- A recovery after the supervisor is killed with SIGKILL also removes a
  `setsid()` helper started by the worker.
- Gates: `cargo fmt --all -- --check`, `cargo clippy --workspace
  --all-targets -- -D warnings`, `cargo test --workspace --all-targets`.

### 2. Gateway skeleton on the Mac, static backends

- `crates/autobahn-gateway`: `gateway` role proxying `/v1/chat/completions`,
  `/v1/completions` and `/v1/models` to statically configured upstreams;
  streaming and non-streaming.
- Bearer tokens from `tokens.toml`; the tagging headers; the SQLite request
  log with the columns in section 6; `/metrics`; `report`.
- A LaunchAgent plist and install instructions.

Acceptance criteria:

- Against a stub upstream that streams with a known delay, the recorded time
  to first token is within 50 ms of the delay, and token counts equal the
  stub's `usage`.
- A request without a valid token gets 401 and no upstream call.
- `report --by job` sums match the rows for three jobs.
- A streaming request whose caller did not ask for usage gets no usage
  chunk, and the row still has token counts.
- A stub that sends headers, then SSE comment lines every 30 s for 320 s,
  then content: a real pi request through the gateway completes. Mutation:
  drop comment lines; pi fails at 300 s.

### 3. `engined` and on-demand Mac engines

- `engined` role: start, health-check and stop llama-server engines in their
  own process groups; state file and restart recovery; byte budget,
  eviction and the wait queue; the wait limit; idle timeout; leases API; the
  unmanaged-engine detector with origins.

Acceptance criteria:

- With a fake engine binary: two concurrent requests for one model start one
  engine; the engine stops after the idle timeout with no requests; a lease
  keeps it up past the timeout.
- With a budget that fits one of two fake engines: a request for the second
  evicts the first when it is idle, waits when it is busy, and gets 503 with
  `Retry-After` after the max wait. Mutation: allow eviction of a busy
  engine; the test fails.
- Killing `engined` with SIGKILL and restarting it leaves no engine process
  from before the kill.
- A real pi request with the provider's `X-Autobahn-Max-Wait: 240` header
  survives a 200 s engine start (a fake slow engine), and a request with
  `X-Autobahn-Max-Wait: 5` against the same start gets 503 with
  `Retry-After` and no bytes before it. Mutation: send response headers
  before the engine is ready; the 503 test fails.
- With a fake engine of `parallel = 1` holding its slot for 250 s, a second
  request with `X-Autobahn-Max-Wait: 5` gets 503 after 5 s from the gateway,
  and the fake engine never receives it. Mutation: forward without checking
  free slots; the test fails.
- An engine started by `engined` has no `AUTOBAHN_WORKER` in its
  environment, even when `engined` itself has one.
- A `llama-server` started by hand appears in `status` and
  `gateway_unmanaged_engines`. Tests that start such a process remove
  `AUTOBAHN_WORKER` from its environment, so a dispatched job running the
  tests does not have the supervisor kill it (section 7b).
- Restart the gateway while a lease is held and one engine runs: the lease
  is still listed with its remaining TTL and the engine is adopted, not
  restarted.
- With a fake engine of `parallel = 1` holding its slot for 20 s, a second
  request with `X-Autobahn-Max-Wait: 60` is forwarded when the slot frees and
  completes.

### 4. Cut pi-local over to the gateway

- Dispatch sets `AUTOBAHN_TASK`, and for workers with `gateway = true` sets
  `AUTOBAHN_GATEWAY_URL` and `AUTOBAHN_GATEWAY_TOKEN` from client.toml's
  `[gateway]` table. pi provider `gateway` in `models.json` with token and
  headers. client.toml pi-local `gateway = true` and `notes`. Stop the
  `nohup` :8081 server first (section 7e). Update `docs/agents.md` and the
  README's worker section.

Acceptance criteria:

- One dispatched pi-local job completes through the gateway, and every
  request row for it has that job id and task ref.
- `autobahn-gateway status` shows no unmanaged engine of origin `worker` or
  `other`.
- An interactive pi request through the same provider (no `AUTOBAHN_WORKER`
  set) succeeds, and its row has an empty job; record which header form
  (`${AUTOBAHN_WORKER}` or `!command`) was needed.

### 5. Join inference usage with attempts

- Add `job_id` to attempts (migration, client sends it, server stores it).
- `report --by job` prints the task and attempt outcome next to each job by
  reading autobahn-server.

Acceptance criteria:

- A recorded attempt has `job_id` equal to the dispatch job id; an attempt
  recorded by an older client has NULL.
- The report for task 4's job shows its request count, tokens and time to
  first token next to the attempt's outcome, and the attempt's
  `input_tokens` and `output_tokens` next to the gateway's sums for the job.
  For pi, `input_tokens` excludes cache reads (`cache_read_tokens` is
  separate; `crates/autobahn-server/src/usage.rs`), so it is compared with
  the gateway's prompt tokens minus cached prompt tokens. A difference over
  5% is flagged.

### 6. Rack engine spike (measurement, go or no-go)

A SystemsLab experiment, not gateway code.

- Run the job shape in section 3 on hv01 with a 4-bit 27B build: record
  queue wait, guest creation, `slipway pull` time and bytes, load, and time
  until `/health` answers at the `auto:1` address.
- Check that the address the gateway computes from the experiment id (the
  `host-setup/data-subnet` rule) matches the guest's, and how step 2 learns
  the guest's slot under `mode = "run"`.
- Run the cancel test on the job shape in section 3 (background `anvil-vm`
  plus a blocking host step).
- From the Mac at home and from a VM on delta, each with an address added in
  the subnet on its data-network interface, connect to that address; record
  whether each works.
- With the engine serving, run `systemslab experiment cancel`; record
  whether the running experiment ends and the guest is destroyed (no
  `reclaiming orphaned guest` line in the next job on that host). Then
  confirm the idle watchdog ends the job on its own.
- Fetch the spec of a queued experiment through the API and read its jobs'
  tags (`systemslab queue` does not print tags).
- Read `experiment_timeout` from hv01's and hv02's agent.toml.
- Find the largest context at which the 4-bit 27B fits the 4090 with
  `parallel = 1`.
- Measure prefill and decode rates on the 4090 and on the Mac engine, four
  runs each, for a cold 34,000-token prompt (the AB-32 average prompt size,
  1.1M input tokens over 32 turns, cached and uncached together) and for the
  same prompt with all but the last 2,000 tokens cached.

Acceptance criteria:

- A journal entry with each number, its command and run count, and a go or
  no-go for rack engines with the reason. A no-go names its reopen condition.

### 7. Rack backend in the gateway

Only after a go from task 6.

- `kind = "systemslab"`: submit at the agreed priority, compute the address
  from the experiment id, health-check, route, stop routing on idle (and
  cancel if task 6 showed cancel works on a running experiment), replace
  before the lifetime limit, yield to queued work.

Acceptance criteria:

- After its starting lease is released and no requests follow, the rack
  engine's experiment ends within the idle limit plus 150 s, and
  `systemslab host list` shows the host idle afterwards. Mutation: disable
  the watchdog and the gateway's cancel call; the experiment is still
  running at the limit plus 150 s.
- With the gateway's cancel call disabled, SIGKILL the gateway while a lease
  is held and keep it stopped (launchd or systemd restart disabled): the
  experiment ends within the idle limit plus 150 s.
- A lease held for 15 minutes with no requests keeps the engine up (the
  heartbeat), and the engine ends within the idle limit plus 150 s of the
  lease's release.
- With an experiment the gateway did not submit, at priority -100 or above,
  queued 10 minutes for the engine's host, the engine finishes its in-flight
  request and ends within the idle limit plus 150 s after that, and the queued
  experiment starts. A second gateway engine queued for the same host does
  not cause a yield.
- A request that arrives while the rack engine is starting or yielding goes
  to another backend or gets 503 within its wait limit; it never waits for
  the rack start.

### 8. Hosted fallback

Only if the owner names a provider (open question 6).

Acceptance criteria:

- A request without `X-Autobahn-Allow-Hosted: 1`, or from a token that does
  not allow hosted, is never sent to the hosted backend, even when every
  local backend fails. Mutation: drop the check; the test fails.
- A hosted response row records the backend and its token counts.

### 9. Graphs

Only if the owner chooses a metrics store (open question 5). Acceptance
criteria to be written with that choice.
