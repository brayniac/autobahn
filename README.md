# autobahn

A software factory: a project tracker, a knowledge base and a dispatch
system that together turn a backlog into reviewed, merged changes. People
and agents share one service layer; agents work through an MCP server,
people through a web UI, and changes to tasks, docs and projects are
recorded in an event log.

The tracker and the knowledge base are the substrate. On top of them:

- Tasks carry their context: bodies, acceptance criteria and handoffs are
  written so an agent with none of the author's history can pick a task up
  cold and leave a handoff the next agent continues from.
- Leads run projects: a lead session — attended, or launched unattended in
  tmux by the client within narrower rules — triages the backlog,
  dispatches workers, reviews each attempt against the diff and the tests,
  records the verdict, merges or sends the work back, and asks the owner
  what only the owner can decide.
- Workers are headless: Claude Code, Antigravity, Codex and pi run tasks
  in worktrees of their own, under a lease; optional settings add a
  sandbox (not for Codex yet), review tiers and a paced weekly budget for
  an Anthropic subscription. An attempt group runs several workers on one
  task, and the choice among them is recorded.
- Attempts, reviews and selections are recorded with their agent and
  model, with token usage where the worker's output reports it; a
  scorecard compares acceptance, speed and cost by worker, model and kind
  of task.
- Research feeds the backlog: a researcher files relevant arXiv papers as
  tasks, and experiment tasks park on measurement infrastructure and
  resume when the results are in.

See [docs/design.md](docs/design.md) for the data model, task leases,
handoffs and the MCP tool list.

## Layout

| Crate | Role |
|---|---|
| `crates/autobahn-server` | Shared team server: MCP, JSON API, storage, lease sweeper. Binary `autobahn-server`. |
| `crates/autobahn-client` | Local stdio MCP for one agent on one machine: git checkpoint and pickup coupled with the server, and dispatch of headless workers under a billing policy. Binary `autobahn-client`. |
| `crates/autobahn-types` | Types both sides serialize. |
| `crates/researcher` | The research tool, a separate program that files arXiv papers as `research-flag` tasks. Binary `researcher`. See [Research tool](#research-tool). |
| `plugins/autobahn-skills` | The agent skills (`autobahn`, `delegate`, `experiment`, `lead-resume`, `lead-suspend`, `maintain`, `research`), packaged for Claude Code, Antigravity, pi and Codex. |

## Quickstart

To connect Claude Code, Antigravity, Codex or pi to a running server, see
[docs/agents.md](docs/agents.md).

```sh
cargo build --release
export AUTOBAHN_DB=autobahn.db

./target/release/autobahn-server user-add brian --name "Brian" --admin
./target/release/autobahn-server customer-add acme --name "Acme Corp"
./target/release/autobahn-server member-add acme brian

# A token for an agent acting for brian. Printed once.
./target/release/autobahn-server token-create brian --agent claude-code --label laptop

./target/release/autobahn-server serve --listen 127.0.0.1:7400
```

Connect Claude Code:

```sh
claude mcp add --transport http autobahn http://127.0.0.1:7400/mcp \
  --header "Authorization: Bearer <token>"
```

Each agent also gets the local client, registered with that agent's token.
It runs in the agent's working directory and handles `checkpoint` (commit,
push, record a handoff) and `pickup` (claim, fetch and check out the
handoff's commit):

```sh
claude mcp add autobahn-client -e AUTOBAHN_TOKEN=<token> \
  -e AUTOBAHN_URL=http://127.0.0.1:7400 -- autobahn-client --agent claude-code
```

### Headless workers

The client can start headless workers on a task (`list_workers`, `dispatch`,
`wait_job`, `job_status`, `cancel_job`, `extend_job`). Workers are configured
per person in `~/.config/autobahn/client.toml` (or `$AUTOBAHN_CONFIG`), each
with its own agent actor token:

```toml
server = "http://127.0.0.1:7400"
dispatch_policy = "small tasks whose acceptance criteria name a test go to pi-local"

[workers.pi-local]
agent = "pi"
model = "qwen3-coder"
billing = "local"          # subscription | local | api
headless = true            # false = interactive-only; dispatch refuses it
command = ["pi", "-p", "--no-skills", "--no-extensions", "--no-mcp", "--no-prompt-templates", "--no-context-files", "--session-dir", "{trajectory_dir}", "--model", "{model}"]
trajectory_format = "pi-session-jsonl"   # upload pi's session with each attempt
token_env = "AUTOBAHN_TOKEN_PI_LOCAL"
notes = "Small edits and test scaffolding."

[workers.claude]
agent = "claude-code"
model = "claude-sonnet-5-5"
billing = "subscription"
headless = true
command = ["claude", "-p", "--output-format", "stream-json", "--verbose", "--model", "{model}"]
trajectory_format = "claude-stream-json"   # the format the uploaded trajectory is labelled with
trajectory_stdout = true                   # upload stdout as the trajectory; needs autobahn-client 0.1.2 or later
token_env = "AUTOBAHN_TOKEN_CLAUDE_WORKER"

[workers.agy-hydrogen]
agent = "antigravity"
model = "gemini-4-hydrogen-high"    # an id from `agy models`
billing = "subscription"            # the Google account signed in with `agy login`; no API key
headless = true
# -p takes the prompt as its value, so "-p", "{prompt}" must come last.
# agy documents no plain-text stdin prompt, so this is the one example with
# {prompt} in its arguments, and its dispatches warn (see below).
# The deny rule keeps a headless worker off the interactive profile's autobahn tools.
command = ["/path/to/agy", "--dangerously-skip-permissions", "--disable-slash-commands", "--settings", '{"permissions":{"deny":["mcp(autobahn/*)","mcp(autobahn-client/*)"]}}', "--output-format", "stream-json", "--model", "{model}", "-p", "{prompt}"]
trajectory_format = "antigravity-stream-json"  # usage-only: extracts counts, never uploads transcript content
trajectory_stdout = true                       # capture stdout into trajectory/stdout.jsonl (stderr stays in worker.log)
token_env = "AUTOBAHN_TOKEN_AGY_WORKER"
```

A command with no `{prompt}` gets the prompt on stdin. Keep it that way:
any process on the machine can read a process's arguments, and `pkill -f`
matches them, so a worker whose command ends in `{prompt}` carries its whole
prompt where an agent's `pkill -f "autobahn/pre-handoff"`, meant for its own
gate run, kills it (AB-2359). `claude -p` reads its prompt from stdin when
it gets none as an argument; so does `pi -p` (`readPipedStdin` in pi's
`packages/coding-agent/src/main.ts`). agy's headless docs give the prompt
only as the value of `-p`, or as JSON lines with `--input-format
stream-json`, which dispatch does not write, so the agy example keeps
`{prompt}`. Dispatch warns for every job whose worker's command has
`{prompt}`; it does not refuse one, so an agent that cannot read stdin can
still run.

`model` for an `agy` worker may also be a Claude id from `agy models`
(`claude-opus-5-5-medium`, `claude-sonnet-5-5-medium`); those draw on the
separate "Claude and GPT models" quota shown by `agy usage` (the owner,
2026-12-18).

`trajectory_format` names the format of the worker's stream or session files
(`pi-session-jsonl`, `claude-stream-json` or `antigravity-stream-json`).
`trajectory_stdout = true` writes the worker's stdout to
`trajectory/stdout.jsonl` (leaving stderr in `worker.log`) and requires
`trajectory_format`; `antigravity-stream-json` requires
`trajectory_stdout = true`. For `pi-session-jsonl` and `claude-stream-json`,
the client uploads the trajectory with the attempt (kept by the server only
for projects opted in to training). For Antigravity workers
(`trajectory_format = "antigravity-stream-json"` or `agent = "antigravity"`),
no transcript content is sent to the server: the client extracts only
aggregate token and turn counts (`input_tokens`, `output_tokens`,
`cache_read_tokens`, `turns`) from `stdout.jsonl` and leaves `trajectory`,
`trajectory_format` and `cost_usd` unset on the attempt; if the worker writes
no `.autobahn-handoff.md`, the fallback handoff includes only the last
`result` event's `status` and `finished_reason` (never `response`, `error`,
or any tail of `stdout.jsonl` or `worker.log`), the exit status and the local
log path(s). `gc` keeps `trajectory/stdout.jsonl` for
`job_dir_retention_days` rather than `uploaded_retention_days`. Counts are
extracted only when `trajectory_format` is set to `antigravity-stream-json`.
Without `trajectory_format = "antigravity-stream-json"`, `agent` must be
`antigravity` (any case); another name is handled as a standard worker, and its
log tail can reach the server. See "Antigravity headless" in `docs/agents.md`
for running `agy` without a terminal and for what was tried. agy-neon and
agy-carbon are the same table with `gemini-4-neon-high` and
`gemini-4-carbon-high`.

Without the `--no-*` flags, pi's system prompt lists the skills,
extensions and prompt templates installed on the machine, with their
paths, and includes one context file (the first of AGENTS.override.md,
AGENTS.md and CLAUDE.md) from pi's agent directory, the worktree, and each
directory above the worktree. That text goes into every recorded
trajectory. `--no-context-files` also leaves out the repository's own
context file; drop that flag if the worker needs it.

The command lines above are examples. A headless agent usually also needs a
flag that lets it edit files and run commands without asking; check each
CLI's documentation. Workers run in their own git worktree under
`~/.local/state/autobahn/jobs/`, with an environment rebuilt from an
allowlist. Variables that can switch a CLI to API billing (`*_API_KEY`,
`ANTHROPIC_*`, `AWS_*` and others; see `is_billing_var`) are dropped for
subscription- and locally-billed workers. That covers the environment
only: an agent's own config files, such as a repository's
`.claude/settings.json`, can still select API billing. See the design doc.

Each job runs in its own supervisor process, detached from the client that
dispatched it, so it keeps running when that client exits or is killed. Its
state is in `~/.local/state/autobahn/supervisors/<job id>/state.json`, and
`job_status`, `wait_job` and `cancel_job` from any client on the machine
that uses the same state directory find it. If a supervisor dies, the next
client to look at the job kills what is left of its worker and releases the
task with a handoff that names the job, the kept worktree and the machine.
On macOS, recovery does not kill members of the worker's process group,
other than the worker itself, that are Apple platform binaries such as
`/bin/sh` or `/usr/bin/git`, because macOS does not return their
environment; their pids are listed in the job's warnings.

The worker writes its handoff to `.autobahn-handoff.md` at the top of its
worktree (`$AUTOBAHN_HANDOFF_PATH`). The worker must not commit it. The
supervisor reads and removes it when the worker exits, and adds
`/.autobahn-handoff.md` to the repository's `.git/info/exclude` when it creates
the worktree, so `git add -A` leaves it out. If any commit from the job's base
commit that is not already on the push remote adds or changes the file
(`git add -f`, or a hook), the supervisor pushes nothing: the job fails with an
error naming those commits, or, when the job was stopped, a job warning names
them.

A client from before job supervisors does not recognise a newer client's
four-part job ids. When a newer client's job gets the branch name
`<remote_branch>-<job id>` because the plain name was taken, an older
client whose own job is running at the time reports that branch's
`remote`/`merge` config as an unexpected change to the shared repository
state, in that job's warnings.

Each worker has two deadlines. `idle_timeout_minutes` (default 20, 1-1440, 0
for none) stops a worker that has shown no progress for that long, and
`max_minutes` (default 240, 1-1440) stops it whatever it is doing. Progress is
new output in the job's log or trajectory, a new commit, a change to
`.autobahn-handoff.md`, or a running shell tool call: a child of a process in
the worker's process group that is in a process group of its own, which is how
Claude Code and pi run shell commands. An MCP tool call is not seen that way;
Claude Code's stream-json output gets a heartbeat line every 30 s while one
runs, which counts as output. The supervisor checks every 10 s. At a deadline
it sends the worker's process group SIGTERM, then SIGKILL up to 60 s later if
the group has not exited, and commits and pushes what the worker left; the job
ends `timed_out`. `job_status` and `wait_job` show `deadline_ms`,
`max_deadline_ms`, `last_progress_ms` and `last_progress`. `extend_job` (a job
id and minutes) keeps a running worker for at least that many more minutes, up
to its cap; a dispatched worker may call it for its own job. `timeout_minutes`,
the old name of `max_minutes`, is still accepted, and its value becomes the
cap. Clients from before these keys refuse a client.toml with `max_minutes` or
`idle_timeout_minutes`; where an older client shares the file, keep
`timeout_minutes`.

```toml
[workers.claude]
# ...
idle_timeout_minutes = 30
max_minutes = 480
```

A worker with `trajectory_format = "claude-stream-json"` has finished when
it prints its final `result` event. If the process has not exited
`result_grace_seconds` later (default 60; 0 turns the rule off; values
above 3600 are clamped to 3600), the supervisor sends its process group
SIGTERM, then SIGKILL, and the job ends by the event: `failed` if
`is_error` is true or `subtype` is not `success`, else `succeeded`;
`stopped_after_result` is true, a warning says so, and the recorded
handoff starts with a note that the worker was stopped. A result printed
while Claude Code lists a running background task (a background shell
command or agent) does not count. `claude -p` stays alive after its result
while a `ScheduleWakeup` is pending, so a worker that relies on a wakeup to
continue is stopped. Clients from before this key refuse a client.toml
that has it.

A worker may set `max_jobs = 1` (or more) to run at most that many of its
jobs at once on the machine; further dispatches are claimed and queued, and
start in order as slots free up. Clients from before `max_jobs` was added
refuse a client.toml that has it, so upgrade every client that reads the
file before adding it.

A shared host can bound the whole agent load with a `[host]` table
(docs/design.md, "The host gate"). It is opt-in: with no `[host]`, nothing
is gated or bounded.

```toml
[host]
min_available_mib = 16384     # floor of MemAvailable, in MiB
max_agent_jobs = 12           # lead sessions + jobs at once, this client
admission_settle_secs = 30    # after an admission, the floor holds the next
lead_memory_high_mib = 24576  # MemoryHigh= of each lead's scope
lead_memory_max_mib = 32768   # MemoryMax= of each lead's scope
job_memory_high_mib = 12288   # MemoryHigh= of each job's scope
job_memory_max_mib = 16384    # MemoryMax= of each job's scope
```

Every key is optional. A dispatch, attended or from a lead, that finds
`MemAvailable` (from `/proc/meminfo`) under `min_available_mib`, or the
running lead sessions and jobs of this client at `max_agent_jobs`, is
claimed and queued (`phase = queued`, as behind `max_jobs`), and its
supervisor log says "waiting in the queue, held by the host gate:
<gate>: <reading>", once each time the gate that holds changes.
`job_status` shows the same reason in the queue's `held_by`. The job
starts, in ticket order, once the reading is back over the floor or a
slot frees. A worker's own `max_jobs` still applies inside the cap.

The floor and the cap work together. The cap is exact while tmux answers:
an admitted job counts from the moment it leaves the queue and a lead
from its tmux session, and every admission decides under one lock, so a
burst cannot pass the cap. When the leads' tmux server is there but tmux
fails or takes over 2 s, the leads are counted from the lead records not
marked ended instead, which can count a dead session but not miss a live
one the leads service launched, and the log says so once (`leads check` on
each run). Without `max_agent_jobs`, nothing is counted and tmux is not run.
The floor reads `MemAvailable`, which shows a new agent's memory only once
it has started, so a burst would all pass on one stale reading. With the
floor set, each admission (a job leaving the queue or a lead launch)
therefore holds the next one for `admission_settle_secs` (default 30; 0
turns it off), and the next one then reads the floor again.
A burst of dispatches on a host near its floor starts one agent per settle
time; the cap bounds the burst however much memory is free.

Set the floor to cover the host's non-agent peak: services, page cache and
the owner's own work. Memory already carved out, such as VM hugepages, is
not in `MemAvailable` and needs no part of the floor. Set
`max_agent_jobs` above `[leads] max_concurrent`: else the lead sessions
alone can fill the cap and their dispatches wait until a lead ends
(`leads check` and the leads service warn). A floor at or above the host's
`MemTotal`, a zero for any key but `admission_settle_secs` (where 0 turns
the settle time off), or a `*_max_mib` under its `*_high_mib` is refused
when the file is read.

On Linux with a systemd user manager, each job's supervisor (and so its
worker and builds) runs in a scope of its own,
`autobahn-job-<id>-<suffix>.scope`, with `OOMPolicy=continue` and the
`job_memory_*` bounds as `MemoryHigh=` and `MemoryMax=`: the kernel
reclaims from agents first and, at the hard limit, kills inside the scope
before VMs and system services feel pressure. Where `systemd-run --user
--scope` does not work, the job runs unscoped, as before, with a warning
in the dispatching process's log. With neither `job_memory_*` nor
`lead_memory_*` set no job scope is started; with only `lead_memory_*`
set, a job still gets a scope of its own, without bounds, so a lead's jobs
do not count against the lead's limit. A client whose binary was replaced
while it runs (an upgrade) still starts scoped jobs. On macOS there is no
`MemAvailable` reading, so only `max_agent_jobs` gates and the scope
bounds do nothing; the leads service and each held job log that once.
Clients from before `[host]` refuse a client.toml that has it.

A worker may set `gateway = true`, which sets `AUTOBAHN_GATEWAY_URL` and
`AUTOBAHN_GATEWAY_TOKEN` in the worker's environment; the agent's own
configuration sends its requests there (docs/inference-gateway.md, A2).
Dispatch reads `[gateway].token_file` when the task is dispatched and uses
its contents with trailing whitespace removed; a queued job keeps the value
read then. A missing, unreadable or empty token file fails the dispatch
before the task is claimed, with a message naming the path. Every worker
also gets `AUTOBAHN_TASK`, the task's ref, gateway workers or not.
`needs_lease`, `lease_wait_s` and `lease_ttl_s` are parsed and have no
effect yet.

```toml
[gateway]
url = "http://gateway.internal:8080"
token_file = "/Users/me/.config/autobahn/gateway-token"
lease_wait_s = 1800   # default 1800
lease_ttl_s = 120     # default 120
```

Clients from before these keys were added refuse a client.toml that has
`[gateway]`, `gateway` or `needs_lease`, so upgrade every client that
reads the file before adding them.

A worker's `env` lists variables to pass through from the client's
environment. Two more keys set variables to fixed values, in place of a
wrapper script around the agent:

```toml
[workers.claude.set_env]
CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS = "3600000"

[workers.claude.set_env_from_file]
CLAUDE_CODE_OAUTH_TOKEN = "/Users/me/.config/claude/worker-token"
```

Dispatch reads the files before it claims the task, removes one trailing
newline, and refuses the dispatch if one cannot be read. A name may be in only
one of the three keys. None of them may hold a name starting with `AUTOBAHN_`
or `GIT_CONFIG_`, or `GIT_DIR`, `GIT_COMMON_DIR`, `GIT_WORK_TREE` or
`GIT_INDEX_FILE`, and a variable that can switch the agent to API billing needs
`billing = "api"`. client.toml must be mode 0600 when a worker has `set_env`.

A job can run with a factory role, under tokens that are limited to its task
and end with it (docs/design.md, "Roles and job tokens"). Create the role's
token on the server with `autobahn-admin token-create HANDLE --agent
integrator --role integrator`, put it in a variable of the client's
environment, and name the variable:

```toml
[roles.integrator]
token_env = "AUTOBAHN_TOKEN_INTEGRATOR"
extra_mcp_servers = ["systemslab"]   # servers besides autobahn's own; default none
```

Then pass `role: "integrator"` to `dispatch` with `worker`. The worker must be
a Claude Code worker whose command starts `claude --strict-mcp-config
--mcp-config <file>`, the file given by its absolute path and followed by
another flag, and passes none of `--plugin-dir`, `--plugin-url`, `--agents`
and `--settings`:

```toml
[workers.claude-role]
agent = "claude-code"
model = "claude-sonnet-5-5"
billing = "subscription"
headless = true
command = ["claude", "--strict-mcp-config", "--mcp-config", "/Users/me/.config/autobahn/worker-mcp.json", "-p", "--output-format", "stream-json", "--verbose", "--model", "{model}"]
trajectory_format = "claude-stream-json"
trajectory_stdout = true
token_env = "AUTOBAHN_TOKEN_CLAUDE_WORKER"   # for its jobs with no role
```

The job runs with a copy of that file that has the job's own token in the
entries for the autobahn server and autobahn-client. Dispatch refuses the role
when the file has a server that is neither of these nor in
`extra_mcp_servers`, or when a token this client holds is anywhere else in the
file, in the worker's command or in its environment. An attempt group takes no
role. A dispatch with no role is refused when the worker's own token belongs to
an actor that has a role. The worker runs as the same user as the client, so
until AB-87 separates them it can read the client's token files.

Clients from before these keys were added refuse a client.toml that has
`set_env`, `set_env_from_file` or `[roles]`, so upgrade every client that
reads the file before adding them.

The pi provider that talks to the endpoint — `baseUrl`, the
`${AUTOBAHN_GATEWAY_TOKEN}` api key and the tagging headers — is described
in docs/agents.md, "pi against the inference gateway".

Job directories (`<state dir>/jobs/<job id>/`) are bounded. Workers build
into `CARGO_TARGET_DIR=<job dir>/target`, unless the worker's `env` lists
`CARGO_TARGET_DIR` to pass the client's value through. A repository whose
instructions tell agents to share another checkout's target directory should
exempt dispatched workers (`AUTOBAHN_WORKER` is set in their environment); a
worker that shares one can link another job's artifacts built from another
commit. The worker prompt tells every worker that `CARGO_TARGET_DIR` is the
job's own directory and to keep it, including a worker whose `env` passes the
client's value through. When a job ends, the
supervisor removes everything in its job directory but the worktree,
`trajectory/`, `worker.log`, `prompt.txt`, the hook files and attempt
files, plus each `build_dirs` path in the worktree that git ignores and
each untracked or git-ignored directory holding cargo's `CACHEDIR.TAG`. Do
not keep files of your own in a job directory. A sweep at client start and
hourly, or `autobahn-client gc [--dry-run]` now, removes a finished job's
kept worktree after `worktree_retention_days` and the whole job directory
after `job_dir_retention_days`. A job whose attempt is on the server with
its whole trajectory, with nothing pending and not parked on experiments,
loses `trajectory/` and `prompt.txt` after `uploaded_retention_days`, and
its whole directory then too if its `worker.log` is empty and its worktree
is gone (the server does not have `worker.log`). The
job's record in `supervisors/<id>/` is never removed, so `job_status` still
answers for it. `gc --dry-run` prints each path it would remove with its
size, and the total. It never removes a worktree with an uncommitted
change or a commit on no remote-tracking ref, and for a job whose spec
names a remote, `git ls-remote` must also show the commits (a kept
worktree is reported in `job_status` warnings and in `gc`'s output). A
kept worktree's ignored files go with it after `worktree_retention_days`.
It never removes a directory a
process has its working directory in, or a job that is still running.
Clients sharing a state directory with different `[gc]` settings each
sweep it, so the shortest retention wins. Clients from before this table
refuse a client.toml that has it, and clients 0.1.25 and older refuse one
that sets `uploaded_retention_days`.

```toml
[gc]
worktree_retention_days = 3   # default 3; 0 removes at the next sweep
job_dir_retention_days = 14   # default 14
uploaded_retention_days = 1   # default 1; 0 removes at the next sweep
build_dirs = ["target", "node_modules", ".venv"]   # the default; [] turns it off
```

A job pushes to its remote's fetch URL, or to a URL listed in client.toml's
`[push]` table. Dispatch refuses a repository where the job's branch would
push anywhere else: a push URL (`remote.<r>.pushurl`,
`url.<base>.pushInsteadOf`) that is not the job's remote's fetch URL, a
`remote.pushDefault` or `branch.<b>.pushRemote` naming a remote whose push
URL is not that fetch URL, or its own config (`.git/config`,
`config.worktree`) setting `core.sshCommand` or `remote.<r>.receivepack`.
A worker's `git config` in an earlier job can leave any of these behind. List a value
you set on purpose in client.toml's `[push]` table. Push URLs are compared
after normalising, so `https://github.com/me/repo` and
`git@github.com:me/repo.git` match and need no entry; the other two are
compared exactly. Values from your global or system git config are not
refused. Clients 0.1.25 and older refuse a client.toml that has this table.

```toml
[push]
urls = ["git@github.com:me/fork.git"]
ssh_commands = ["ssh -i ~/.ssh/work_key"]
receive_packs = []
```

When a job ends, the supervisor kills every process the worker started that
is still running, wherever its process group or session is, and names each in
the job's warnings (docs/design.md, "Ending a job's processes"). Executable
names in `[sweep] keep` are left running and named as kept. The default keeps
shared daemons; a list you set replaces it.

While the worker runs, the supervisor checks every 30 s for an inference
engine among its processes that is listening on a TCP port, and stops it:
`llama-server`, `ollama`, `vllm`, `mlx_lm.server`, `sglang.launch_server`,
and executable names in `[sweep] engines`.

```toml
[sweep]
keep = ["sccache", "gpg-agent", "git-credential-cache--daemon"]  # the default
engines = []   # more executable names to stop as inference engines
```

`ssh` is not in the default. If you use ssh `ControlPersist` masters and want
one a job started to stay up, add `ssh` to `keep`. That also keeps any other
ssh process the worker leaves, such as an `ssh -fN -L` tunnel.

Clients 0.1.25 and older refuse a client.toml that has this table, so upgrade
every client that reads the file before adding it.

`review_tier` tells a lead how deep to review a worker's attempt: T0
(mechanical), T1 (light: claims, a mutation check of each changed test and
a trace of its expected values, merge and gates) or T2 (full), from the
attempt's diff, the repository's `.autobahn/review-tiers.toml` and the
task's earlier rejects (docs/design.md, "Review tiers"). Every review stays
full until you turn the tiers on in client.toml; clients 0.1.25 and older
refuse a client.toml that has this table.

```toml
[review]
tiers = false                    # the default
t1_model = "..."                 # a T1 reviewer's model; default the session's
```

Stopping a supervisor with SIGTERM, SIGINT or SIGHUP while its worker runs
stops the worker, commits what the worker left to a side branch named
`<remote_branch>-<job id>` (for example `task/web-1-<job id>`; trailing
`-<job id>` suffixes of `<remote_branch>` are dropped first, so a job that
continues on a side branch does not nest the name), pushes it, and releases the task with a handoff naming that branch. A job whose
worker's head does not fast-forward the task branch pushes to the same side
branch when someone else moved the task branch during the job; when nobody
did, it keeps the task branch's commit on `<side branch>-replaced` and
replaces the task branch. Nothing deletes side branches or `-replaced`
branches: delete one with
`git push <remote> --delete <branch>` once its work has been taken or
discarded. On macOS, `pkill autobahn-client` matches supervisors as well as
MCP servers and so stops every job; on Linux a supervisor is named
`autobahn-job` and `pkill autobahn-client` leaves it running.

### The skills

`plugins/autobahn-skills` holds seven skills. `autobahn` is the procedure
agents follow to pick up a task, checkpoint and hand off; `delegate` is the
procedure for dispatching a task to a headless worker and reviewing the
result. `lead-suspend` and `lead-resume` hand a lead session (the one that
dispatches, reviews and merges a project's tasks) to the next one through
the project doc `handoffs/lead-<date>`. `maintain` is what a maintainer
sweep's triage worker follows (see "Maintainer sweeps"). `experiment` files,
runs and reviews a task answered by measurement on SystemsLab. `research`
triages research flags, reads the papers that may matter in a separate
reading task, and answers the flags. The servers' own instructions and
tool descriptions are the fallback for an agent without them. In Claude
Code they are `au:autobahn`, `au:delegate`, `au:lead-suspend`,
`au:lead-resume`, `au:maintain`, `au:experiment` and `au:research`;
docs/agents.md has the details. Install them in each
agent (paths are relative to a checkout of this repository):

```sh
# Claude Code
claude plugin marketplace add ./
claude plugin install autobahn-skills@autobahn

# Antigravity (or point ~/.gemini/config/plugins.json at ./plugins to load in place)
agy plugin install ./plugins/autobahn-skills

# pi (the root package.json points pi at the skills directory)
pi install ./

# Codex
mkdir -p ~/.codex/skills
for s in "$PWD"/plugins/autobahn-skills/skills/*/; do ln -sfn "${s%/}" ~/.codex/skills/; done
```

A test (`crates/autobahn-client/tests/skill.rs`) fails if a skill's
tool table names a tool its server does not have, or if the `autobahn`
skill's table leaves out a client tool.

When serving on a hostname other than localhost, pass it with
`--allowed-host autobahn.example.internal`; `/mcp` rejects requests whose
`Host` header is not on the list.

### Journal sync

If a project's repository keeps an engineering journal in `docs/journal/`,
copy it to the server so `search_knowledge` finds it without a checkout:

```sh
export AUTOBAHN_TOKEN=...            # a trusted actor's token
autobahn-client journal-sync --project WEB --repo ~/src/web --dry-run
autobahn-client journal-sync --project WEB --repo ~/src/web
```

It fetches and reads the entries from the remote's default branch, never from
the working tree, and the remote must fetch from the project's `repo`. Hits
have `source` `journal` and carry the entry's path, commit and status. Run it
by hand after journal entries merge; nothing runs it on a schedule. See
"Journal sync" in the design doc.

### Owner memory approval commands

Shared memories that carry `authority = 'owner'` or `scope = 'user'` can only
be activated, verified or retracted by a `kind = 'human'` actor (`docs/memory.md`
Section 3). Create a human token once with
`sudo autobahn-admin token-create <handle> --label <label>` (without `--agent`),
and never place it in `AUTOBAHN_TOKEN`, an agent's MCP config, or a worker's
`client.toml` entry.

`autobahn-client` provides three subcommands that accept only a human actor's
token (verified with `whoami` before any read or write; they never take `--token`
or read `AUTOBAHN_TOKEN`, and never print or log the token):

```sh
autobahn-client memory-pending [--include-stale] [--project KEY] [--customer SLUG] [--scope SCOPE]
autobahn-client memory-approve <id> [<id> ...] [--scope ...] [--project ...] [--allow-similar --distinct-reason ...]
autobahn-client memory-approve <id> [<id> ...] --retract --reason "..."
autobahn-client memory-approve --batch <batch-id> [--allow-similar --distinct-reason ...]
autobahn-client memory-verify <id> [<id> ...]
```

Each command reads the human token from, in order: `--token-stdin` (first line
of stdin; with `--batch`, confirmation is read from the next line),
`--human-token-file <path>` (mode `0600`), `[memory] human_token_cmd` in
`client.toml`, or `$XDG_CONFIG_HOME/autobahn/human-token` /
`~/.config/autobahn/human-token` (mode `0600`). `memory-approve --batch` prints
every matching proposed memory, asks for confirmation, and sends
`review_memory(action: "accept")` only for the exact `(id, updated_at)` pairs
it printed, reporting any refused item and continuing with the rest.

```toml
[memory]
# Program and arguments (no shell) that print the human token on stdout.
human_token_cmd = ["security", "find-generic-password", "-a", "me", "-s", "autobahn-human", "-w"]
```

Clients from before `[memory]` was added refuse a `client.toml` that has this
table, so upgrade every client that reads the file before adding it.

### Maintainer sweeps

`autobahn-client maintain <PROJECT>` reads a project's GitHub repositories
with `gh api` (GET only): new and changed issues and PRs, the default
branch's commit statuses and check runs, Dependabot, code-scanning and
secret-scanning alerts the token can read, and `task/*` and `*-replaced`
branches whose task is done or whose PR merged or closed. When anything is
new since the last sweep, it creates a task labelled `maintain-sweep` with
the diff and dispatches a worker to triage it. The worker files tasks, adds
notes to linked tasks and writes the summary doc `maintain/sweep-<time>`.
It writes nothing to GitHub. When nothing is new, no task is created and
nothing is dispatched. docs/design.md, "Maintainer", has the details.

Set the repositories once with `update_project` (`repos`, a list of
`owner/name`). An empty list sweeps the GitHub repository in the project's
`repo`. Then configure the sweep and its triage worker in client.toml:

```toml
[maintain]
interval_minutes = 60   # least time between sweeps of a project; default 60
worker = "triage"       # worker that triages a non-empty diff; default "triage"

[workers.triage]
agent = "claude-code"
model = "claude-sonnet-5-5"
billing = "subscription"
headless = true
command = ["claude", "-p",
  "--permission-mode", "dontAsk",
  "--tools", "",
  "--setting-sources", "",
  "--strict-mcp-config", "--mcp-config", "/Users/me/.config/autobahn/triage-mcp.json",
  "--allowedTools", "mcp__autobahn__get_task,mcp__autobahn__search_tasks,mcp__autobahn__create_task,mcp__autobahn__log_progress,mcp__autobahn__list_docs,mcp__autobahn__write_doc",
  "--output-format", "stream-json", "--verbose", "--model", "{model}"]
trajectory_format = "claude-stream-json"
trajectory_stdout = true
token_env = "AUTOBAHN_TOKEN_TRIAGE_WORKER"
```

`triage-mcp.json` (mode 600) lists the autobahn server only, at the URL
`maintain` uses (`--server`, else client.toml `server`) plus `/mcp`, with
the triage worker's token:

```json
{"mcpServers": {"autobahn": {"type": "http", "url": "http://127.0.0.1:7400/mcp",
  "headers": {"Authorization": "Bearer <the triage worker's token>"}}}}
```

The triage worker must not be able to write to GitHub, and `maintain`
refuses to dispatch one that could. `gh` reads its token from the macOS
keychain or its own config, so any worker with a shell could use it.
`maintain` accepts only a `claude-code` worker whose command runs
`claude` directly (not a wrapper script or `sh -c`, whose flags it cannot
see) and passes:

- `--tools ""`: no built-in tools, so no Bash, Edit, Write or WebFetch.
  `--allowedTools` alone is not enough: with
  `--dangerously-skip-permissions`, a session limited that way still ran
  Bash.
- `--permission-mode dontAsk`: a tool runs only if an allow rule names it.
  Allow rules come from `--allowedTools` and from settings files.
- `--setting-sources ""`: no settings file is loaded, so allow rules in
  your `~/.claude/settings.json` do not apply and `--allowedTools` is the
  only list.
- `--strict-mcp-config` and an `--mcp-config` naming exactly one server:
  `"type": "http"` at the autobahn server's `/mcp`. The MCP servers
  registered for your own sessions are not loaded. The autobahn-client
  server is one of those, and its `checkpoint` pushes. A GitHub MCP server
  is refused too.
- `--allowedTools` naming only that server's tools (`mcp__autobahn__...`
  when the server is named `autobahn`).

The command must not pass `--dangerously-skip-permissions`, another
permission mode, `--settings`, `--add-dir`, `--plugin-dir` or
`--plugin-url`, and it may pass no flag other than these: -p, --print,
--permission-mode, --tools, --setting-sources, --strict-mcp-config,
--mcp-config, --allowedTools, --disallowedTools (or their dashed
spellings), --output-format, --input-format, --verbose, --model,
--max-budget-usd and --effort. Every other argument must be a value of
the flag before it, except `{prompt}`, which may only come last; leave it
out, as above, so the prompt goes on stdin. A bare word such as `plugin`
would be read as a subcommand. An `--mcp-config`
file path must be absolute, because the worker runs in the job's worktree.
`--mcp-config` and `--allowedTools` take every following argument up to
the next flag, so keep a flag between them and `{prompt}` if you use it.
`maintain` also dispatches the job with `no_push`, so the supervisor
commits and pushes nothing the worker leaves, and a changed worktree is
kept for inspection.

`autobahn-client maintain AB --dry-run` prints the diff without storing
anything; it does not check the worker. A run less than `interval_minutes`
after the last sweep exits without reading GitHub (`--force` overrides
this). A run while the previous sweep's task is still `in_progress` logs
that and skips. A run that finds the previous sweep's task still `ready`
(its dispatch or its job failed) dispatches that task again and does not
read GitHub; it does so at most once per `interval_minutes`, and after 3
retries it moves the task to `blocked` for the lead and sweeps as usual. A run that can read none of the project's repositories (`gh`
missing or logged out) exits 1 and leaves the cursor where it was. Each run
needs `AUTOBAHN_TOKEN` (the actor that creates the sweep task), the
worker's token (its `token` or `token_env` in client.toml), `gh` logged in,
and the checkout the triage job's worktree is made from (`--repo`, default
the current directory). Schedule it with launchd or systemd. The timer may
fire more often than the interval.

Every variable the worker's `env` lists in client.toml must also be set in
the timer's environment, since a timer does not inherit your shell's or
session's: for a Claude Code worker with `env = ["CLAUDE_CONFIG_DIR"]`, put
`CLAUDE_CONFIG_DIR` in the EnvironmentFile (systemd) or
`EnvironmentVariables` (launchd). Without it the worker would start in
Claude Code's default profile, whose MCP servers may not authenticate, so
`maintain` and `resume` exit with status 1, naming the missing variables,
before they take the project lock or read any task. The MCP `dispatch` tool
starts the worker and puts the same message in the job's warnings, because
a session started without `CLAUDE_CONFIG_DIR` is in the default profile
already.

macOS, `~/Library/LaunchAgents/local.autobahn-maintain-ab.plist` (mode 600,
since it holds tokens), loaded with
`launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/local.autobahn-maintain-ab.plist`:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>local.autobahn-maintain-ab</string>
  <key>ProgramArguments</key>
  <array>
    <string>/Users/me/.cargo/bin/autobahn-client</string>
    <string>maintain</string>
    <string>AB</string>
  </array>
  <key>WorkingDirectory</key><string>/Users/me/src/autobahn</string>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key><string>/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/Users/me/.local/bin</string>
    <key>AUTOBAHN_TOKEN</key><string>...</string>
    <key>AUTOBAHN_TOKEN_TRIAGE_WORKER</key><string>...</string>
    <!-- each name in the worker's env, e.g. CLAUDE_CONFIG_DIR -->
    <key>CLAUDE_CONFIG_DIR</key><string>/Users/me/.claude-work</string>
  </dict>
  <key>StartInterval</key><integer>900</integer>
  <key>StandardErrorPath</key><string>/Users/me/Library/Logs/autobahn-maintain-ab.log</string>
</dict>
</plist>
```

Linux, a user unit pair enabled with
`systemctl --user enable --now autobahn-maintain@AB.timer`:

```ini
# ~/.config/systemd/user/autobahn-maintain@.service
[Unit]
Description=autobahn maintainer sweep of %i

[Service]
Type=oneshot
WorkingDirectory=%h/src/autobahn
# AUTOBAHN_TOKEN=..., the worker's token variable and each name in the
# worker's env (CLAUDE_CONFIG_DIR=/home/me/.claude-work), mode 600
EnvironmentFile=%h/.config/autobahn/maintain.env
ExecStart=%h/.cargo/bin/autobahn-client maintain %i
# The dispatched job's supervisor is detached and must outlive this run;
# the default KillMode=control-group would kill it when maintain exits.
KillMode=process

# ~/.config/systemd/user/autobahn-maintain@.timer
[Unit]
Description=autobahn maintainer sweep of %i, every 15 minutes

[Timer]
OnBootSec=5min
OnUnitActiveSec=15min

[Install]
WantedBy=timers.target
```

Under launchd no extra setting is needed: launchd kills the finished
job's process group, and the supervisor calls `setsid`, so it is in a
group of its own.

### Attempt groups

An attempt group is several jobs of one task from one base commit with one
prompt, run one after another, for comparing workers on the same problem
(docs/design.md, "Attempt groups"). Call `dispatch` with `workers` in place
of `worker`:

```json
{"task": "WEB-12", "workers": ["claude", "pi-local"]}
```

- `samples`: run each listed worker this many times. A single worker needs
  2 or more. A group has at most 32 jobs.
- `base`: the commit id to start from. The default is the latest handoff's
  commit, else the tip of the remote's default branch.
- `handoff`: `latest` (the default) puts the task's latest handoff in the
  prompt; `none` leaves it out, and is required when `base` is not that
  handoff's commit.
- `repo_url`: the repository, when the task has no handoff and its project
  records none.

The call returns a group id (`g...`) once the first job has started (or is
queued, when `max_jobs` is full). A
running `autobahn-client` starts each later job when the one before it has
ended, checking every `[resume] interval_minutes`. Each job pushes to a
branch of its own, `task/<ref>-<group id>-<job id>`.

`wait_job`, `job_status` and `cancel_job` take the group id. `cancel_job`
ends the whole group; to end one job and go on with the next, pass that
job's id. When a job cannot be started, the group's `needs_lead` says why;
fix the cause, then call `dispatch` with the task and `group`. While a group
is open, `pickup` and a single `dispatch` of its task are refused.

Each attempt records the other jobs of the group whose ids its trajectory
contains (`sibling_refs`, returned by `get_group`), which shows whether a
worker could have read an earlier job's work. If your agent registers the
autobahn MCP servers under other names than `autobahn` and
`autobahn-client`, list them in client.toml, at the top level or for one
worker:

```toml
autobahn_mcp_servers = ["work-tracker", "work-client"]
```

### Experiment tasks

A task labelled `experiment` is a question answered by SystemsLab runs
(the `experiment` skill; docs/design.md, "Experiments"). `dispatch` gives it
the `autobahn-experiment` prompt. Its worker may park instead of waiting
for the lab: it writes `autobahn-park: systemslab <experiment id>` lines in
its handoff, and the task goes to `blocked` instead of `review`. Only a job
dispatched with that prompt parks, and lines inside a code fence do not
count.

A running `autobahn-client` (the MCP server of any session on the machine
other than a dispatched worker's) dispatches each parked task of the projects listed in client.toml's
`[resume.projects]` again once SystemsLab reports every experiment it names
as finished. It checks at start and every `[resume] interval_minutes`
(default 5; 0 turns it off), with its own token, and re-reads the file
before each check:

```toml
[resume]
interval_minutes = 5

# The worker must be able to run SystemsLab commands (not the triage worker).
[resume.projects.INFRA]
worker = "claude-opus"
repo = "/Users/me/src/infra"          # the checkout job worktrees are made from
systemslab_url = "http://systemslab"  # optional: else SYSTEMSLAB_URL in the client's environment
# systemslab = "/opt/homebrew/bin/systemslab"  # optional: else `systemslab` on PATH
```

A project not listed is not resumed. The check runs only while a client is
connected; an experiment that finishes overnight is dispatched when the
next session starts. The client logs each dispatch, each project skipped
because another check holds its lock, and each failure to its stderr at the
default level (`warn`); a task still waiting is logged only with
`RUST_LOG=info`. A task that cannot be resumed gets a progress note. A
`systemslab` call that takes over 60 seconds is killed and counts as an
unreadable state for that check.

`autobahn-client resume <PROJECT>` runs one check by hand or from a timer,
for a machine where no session stays open. It takes the worker, repository
and SystemsLab settings from the project's table (`--worker`, `--repo`,
`--systemslab`, `--systemslab-url` override them), needs `AUTOBAHN_TOKEN`
and the worker's token variable and `env` variables like `maintain` (it
exits with status 1 when one is unset). `--dry-run` prints each parked task,
what it waits on, and whether a check would refuse it for its role. For a
timer, follow `maintain` above with
`resume <PROJECT>` in place of `maintain <PROJECT>`; every 5 minutes is
enough for experiments that run for tens of minutes.

A timer's environment does not carry your shell's `SYSTEMSLAB_URL`. Set
`systemslab_url` in the project's table, pass `--systemslab-url`, or set
`SYSTEMSLAB_URL` in the unit (`Environment=` for systemd,
`EnvironmentVariables` in the launchd plist); without it every state is unreadable. A run exits 1 when any
experiment's state could not be read, a dispatch failed, a task parked by a
job with a role was refused because that role cannot be used here or
because a later handoff has no role, or a task's handoffs or note could not
be read or written; after 3 consecutive
unreadable runs on one parked handoff the task gets a progress note. To
stop a parked task from resuming, remove its `experiment` label or record a
handoff with no park lines. A later handoff with no role does not end the
role of a job that parked the task, and `dispatch` with no role refuses
such a task; a trusted actor that may accept tasks lets the role go with a
handoff that has the line `autobahn-role: none` (docs/design.md, "Resuming
a parked role job").


### Automatic lead sessions

The client service (`autobahn-client service`, not the MCP client) can
start a lead session for a project when the server reports it needs one,
and manage it in tmux (docs/design.md, "Lead sessions in tmux"). It is off
by default:

```toml
[leads]
enabled = true
max_concurrent = 2                  # leads at once on this machine
labels = ["gpu"]                    # optional: matched against the project's lead.requires
# tmux = "/opt/homebrew/bin/tmux"   # optional: else tmux on PATH
# allow_unsandboxed_workers = true  # see below
# credentials_warn_hours = 48       # warn this long before the lead login expires
# stale_demand_minutes = 60         # after a clean end, reasons that lead is
#                                   #   presumed to have handled wait this long

[leads.projects.AB]
repo = "/Users/me/src/autobahn"     # the checkout the lead starts in
command = ["claude"]                # an interactive CLI; no -p
# enabled = true
# research_inbox = false            # count research flags as demand
# ready_aged = false                # count ready tasks untouched for
# ready_aged_minutes = 45           #   this long as demand (AB-3694)
# start_after_minutes = 10          # the oldest reason must be this old
# min_gap_minutes = 30              # after a session ends
# max_sessions_per_day = 6          # UTC
# suspend_grace_minutes = 15        # after the suspend instruction, then a kill
# idle_minutes = 30                 # idle at the prompt, then a wind-down
```

The service reads the file again every minute: unlisting a project (or
turning `[leads]` off) winds its lead down, and other changes apply at the
next launch. Leads run on the service's own tmux server, so your own tmux
is never touched; attach with the command `autobahn-client leads` prints
(`tmux -S <state_dir>/leads/tmux.sock attach -t lead-AB`).

Before each launch of a `claude` lead the service runs a preflight
(docs/design.md, "The launch preflight"), in the login of its own
environment (`CLAUDE_CONFIG_DIR`, else `~/.claude`). It writes the repo's
trust record into the CLI's config when it is missing, so no trust prompt
appears, and the answers to a new profile's first-run prompts: onboarding
done (no theme picker) and, unless you turned them on, browser tools off
(no "Claude in Chrome extension detected"). It checks that the login's
credentials file is there and has not expired: if it has, no lead launches
and a task asks you to sign in again (`claude auth login`), and it closes
once the login is valid; 48 hours before the expiry (`[leads]
credentials_warn_hours`) a task warns you once. On macOS such a file is only
reported as not checked, since the login may be in the keychain. It launches
the CLI with `DISABLE_AUTOUPDATER=1`, so lead sessions never stop at an
update prompt: update the lead CLI yourself (`claude update`). It checks that
the login has the MCP servers `autobahn` and `autobahn-client` (at user
scope, for the repo, or in its `.mcp.json`) and the skills plugin
(`autobahn-skills@autobahn`) enabled, reading their names only; without
them a lead could not claim its lease, so none launches and a notice
names the file and what is missing. `leads check` shows each
project's preflight. A failed preflight is not a death. Other lead CLIs
(agy, pi) are not checked. A `claude` lead that still stops at a prompt
is killed at the 3-minute timeout below, and the client asks you at once,
on a task with its screen, to answer the prompt by hand and reset.

A session that has not claimed the lead lease 3 minutes after its launch
is killed and counted as a death; a likely cause is a lead started
without its MCP tools, which `leads check` checks. After 3 deaths in a
row the client stops, and asks you on a task "automatic lead for AB keeps
dying" whether to reset or disable.

After a clean suspend, demand that lead was launched for, and the tasks
it was launched for that its own handoff lists again, launch no new lead
for `stale_demand_minutes` (60); a reason still there after that launches
one. A task its handoff lists that it was not launched for starts the
next lead after `min_gap_minutes`. So a task that waits all day starts a
lead about an hour after each one ends, and a list that changes each
session can start one after each cooldown. Launches for such listings
and expired reasons leave the day's last one under `max_sessions_per_day`
for new demand, such as your answer, unless the cap is 1; `leads` says
so in the project's row while that holds. A lead that dies, or other new
demand, can still take that last launch first. A client.toml with
`stale_demand_minutes` is refused by older clients.

A job's worker that runs without `[isolation]` can reach the leads' tmux
socket and type into a lead. So the service launches no lead while any
headless worker runs unsandboxed for the project, unless you set
`allow_unsandboxed_workers = true` to accept that.

Automatic work can be held to a share of the account's weekly quota
(docs/design.md, "The automatic-work budget"), read the way Claude Code's
`/usage` reads it:

```toml
[subscriptions.anthropic]
automatic_share = 0.5          # the default; 0 pauses automatic work, 1 only when the account is spent
# pacing = "linear"            # the default: the share accrues over the week
# burn_window_hours = 12       # the default: the last hours may use burn_share
# burn_share = 1.0             # the default; 0 to 1, the limit in those hours
# credentials = "~/.claude/.credentials.json"   # the default
# keychain_service = "..."     # macOS: the keychain item the login is in

[workers.claude]
subscription = "anthropic"     # billing = "subscription" workers only

[leads]
subscription = "anthropic"     # the account lead sessions bill
```

The share is paced: a day into the week, automatic work may have used a
seventh of it. In the last `burn_window_hours` before the weekly reset the
limit lifts to `burn_share`, since unused quota is lost at the reset.
`pacing = "none"` allows the whole share at once, and `burn_window_hours =
0` turns the burn window off. At or past the limit, the service launches
no lead (a notice says which limit: ahead of pace, share spent, or burn
window's allowance spent; running leads finish under the idle rule), and a
`dispatch` of a worker naming the subscription warns on the job and
proceeds. While the usage cannot be read (or the reading is stale) the
service launches no lead either, and a `dispatch` warns and proceeds.
With `automatic_share = 1` nothing is paced: the service launches no lead
once the account's own weekly limit is used up, until its reset, also when
the account could go on with paid extra usage. While the usage cannot be
read it launches leads as usual, and a notice says that the account is not
checked. Only the weekly limit is read, so a spent 5-hour window still
gets a launch: that lead stops at Claude Code's usage-limit banner, and
the service kills it, backs off (30 minutes, doubling to 4 hours) and, from
the second in a row, raises a notice that names the subscription. On
macOS the token is read from the keychain item Claude Code keeps its login
in as well as from the profile's credentials file, and the one with a live
token is used (the later expiry when both are live), so a stale file beside
a live keychain login stops nothing; `leads check` names the file or item
each subscription's usage was read with. An open burn window and an
unreadable or stale budget raise notices of their own; a budget notice that
names its window's reset expires there.

An unattended lead dispatches only workers naming the subscription it
was launched under or `billing = "local"` ones; `dispatch` refuses any
other (docs/design.md, "A lead's dispatch is confined to its own
subscription"). With no `[leads]` subscription set, unattended leads may
dispatch local workers only.

With several accounts, `[leads] subscriptions = ["a", "b"]` lists the
pools and each `[subscriptions.<name>]` may set `vendor` and `profile`
(the login's config directory, set in the launch environment as
`CLAUDE_CONFIG_DIR` for claude, or as `profile_env` for another vendor).
A pool with an explicit `vendor` serves only leads of that vendor; one
without serves every lead, and a lead no pool serves is not launched. A
subscription of a vendor other than claude has no usage reader and must
set `automatic_share = 1` or `0`. A launch runs under the pool whose burn
window is open, else the one whose window resets soonest — unused quota
is lost at the reset — and a spent pool falls through. `profile =
"~/.claude"` is the default login: its leads run with `CLAUDE_CONFIG_DIR`
unset, since set to `~/.claude` Claude Code reads another config file
(`~/.claude/.claude.json`, not `~/.claude.json`). Any other profile needs
what the default one has, each step run with `CLAUDE_CONFIG_DIR` set to
it: a login (`claude auth login`), both MCP servers (the `claude mcp add`
commands above, with `--scope user`) and the plugin (`claude plugin
install autobahn-skills@autobahn`). A pool whose login lacks a server or
the plugin falls through like a spent one, and the notice `lead-tools`
says which. Each login is
checked in its own profile; the launch log and `leads check` name the
choice and the reason (docs/design.md, "Routing automatic work across
subscriptions"). An account's monthly API credit can be a pool of its
own: `[subscriptions.<name>.api_credit]` names the grant, the billing
cycle day and the reserve kept back, and a `billing = "api"` worker with
`api_credit = "<name>"` is refused while the credit is exhausted or
unreadable, unless the table sets `allow_over_credit = true`.

The `[host]` table (see "Headless workers") gates launches too: a lead
launch that would cross `min_available_mib` or `max_agent_jobs`, or that
comes within `admission_settle_secs` of the last admission, is deferred
and the round retries, as over budget. Each launch reads the gate fresh,
under the same lock as the dispatches, so one round launches at most one
lead per settle time with the floor set. While the floor or the cap holds,
a client-wide notice names it (`host-min_available_mib` or
`host-max_agent_jobs`); a new reading updates its text without telling
the sessions again. Live lead sessions count toward `max_agent_jobs` with
the jobs. `lead_memory_high_mib` and `lead_memory_max_mib` become
`MemoryHigh=` and `MemoryMax=` of each lead's `OOMPolicy=continue` scope,
so an OOM kill at the limit takes one process, not the session; where the
scope cannot be started the lead runs bare, as before. `leads check`
prints a `host:` line with the current reading, the count, and the gate
that holds, if any, and the scope properties.

`autobahn-client leads` lists each project's session and state; `leads stop
AB` winds AB's lead down; `leads reset AB` clears its death count and an
owner's "disable"; `leads check [AB]` says why a lead does not launch.
Problems also show in `autobahn-client notices`.

## Commands

| Command | Purpose |
|---|---|
| `serve` | HTTP server: MCP at `/mcp`, JSON API at `/api`, the read-only web UI at `/`, `/healthz`, unauthenticated `/metrics`. Also runs the lease sweeper. |
| `user-add`, `token-create`, `token-list`, `token-revoke` | Users and bearer tokens. `token-list` shows each token's id, user, agent, label and times (created, last used, expires, revoked), never the token, and leaves out revoked and expired ones without `--all`; `token-revoke` takes the token, `--id` or a unique `--label`. |
| `token-create --held`, `actor-intake HANDLE [--agent NAME] trusted\|held` | An actor's intake setting. A new actor is `trusted` unless `token-create` is given `--held`, so existing bootstrap scripts are unchanged. A held actor's tasks are created proposed, in `backlog`, and cannot be claimed or dispatched until a trusted actor accepts them with the MCP tool `accept_task` (or declines them with `update_task` state `canceled`, which needs `can_accept`, as `accept_task` does); `attention` lists them as kind `proposed` (research flags apart, see `actor-flags`), and `project_brief` counts them in `inbox`, not with the work. A held actor cannot change any task's state or use `force`, and its edit of a task's title, body, acceptance or labels makes that task proposed again (refused while anyone holds the task's lease, and on a task in `review` or `blocked`). `accept_task` takes the `updated_at` the accepter read and is refused if the task changed since. `--held` is refused for an actor that already exists as trusted; `actor-intake` changes an existing actor, and tasks it already proposed stay proposed. See "Intake gate" in the design doc. |
| `token-create --worker`, `actor-accept HANDLE [--agent NAME] allow\|deny` | Whether an actor may call `accept_task`. Create worker tokens (the ones in autobahn-client's `client.toml`) with `--worker` so a worker cannot accept a proposed task. A new actor can accept unless given `--worker`. The 0014 migration sets every actor that has recorded an attempt to cannot-accept, and recording an attempt does the same for an actor created later. `whoami` shows `can_accept`. |
| `token-create --no-claim`, `actor-claim HANDLE [--agent NAME] allow\|deny` | Whether an actor may call `claim_task` (and so `dispatch` or `pickup` a task). A new or existing actor can claim unless given `--no-claim`. Use it for a held actor that only proposes tasks, such as a paper finder; leave it on for a held actor that works on accepted tasks, such as the maintainer's triage worker. `--no-claim` is refused for an actor that already exists and can claim; `actor-claim` changes it. `whoami` shows `can_claim`. |
| `actor-flags HANDLE [--agent NAME] on\|off` | Whether an actor files research flags (off for every actor). A proposed task created by an actor with it on that carries the label `research-flag`, and whose title, body, acceptance and labels no other actor has changed, is a flag: `attention` and the Inbox page's list leave it out, so it does not set "Needs you", and the brief's `inbox`, the overview's research flags column and the Inbox page's flags table count it. Turn it on for the research tool's actor, together with `actor-intake ... held`. Turning it off with flags open returns each one to `attention`. See "Research flags" in the design doc. |
| `token-create --role ROLE`, `actor-role HANDLE [--agent NAME] ROLE\|none` | An actor's role: `lead`, `researcher`, `maintainer`, `security_auditor`, `worker`, `reviewer`, `security_reviewer`, `integrator`, `experimenter`, `perf_engineer`, `planner`, `release_operator` or `auditor`. The role decides the actor's intake, accept, claim and flags settings, so `actor-intake`, `actor-accept`, `actor-claim` and `actor-flags` refuse an actor that has one, and `token-create --role` cannot be combined with `--held`, `--worker` or `--no-claim`. It also decides whether the actor may record reviews and complete tasks (only `lead` may). The token of any role but `lead` and `researcher` can only issue and revoke job tokens. `token-create --role` is refused for an actor that already exists without that role; `actor-role` changes it. `none` clears the role and keeps the settings it left. A change of role revokes the actor's job tokens. `whoami` shows `role`. See "Roles and job tokens" in the design doc. |
| `token-create HANDLE --answer` | An answer token for the user's human actor: accepted only to read and answer owner questions (and `whoami`), refused for everything else. Paste it once on the web UI's `/inbox/token` page to answer from the inbox. With web sign-in configured (see "Web sign-in"), a signed-in browser needs none. |
| `propose-tasks --label LABEL [--project KEY] [--dry-run]` | Mark existing open tasks (`backlog` or `ready`) carrying LABEL, created by an actor with `files_flags` on, with `proposed = 0`, no `task_accepted` event, and neither `relevant` nor `not-relevant` as proposed in `backlog` (AB-546). Advances `updated_at` by the intake-gate rule and records a `task_updated` event with `reproposed: true` (plus `state` when moving from `ready`). Skips and reports matching tasks holding a live lease (expired leases are not treated as live and are cleared). Runs one transaction per project, resolves `--project` across current keys and former-key aliases, reports changes without writing under `--dry-run`, and is safe to repeat. See "Research flags" -> "Existing flags" in the design doc. |
| `customer-add`, `member-add` | Customers and who can see them. Non-admin users see only customers they are members of. |
| `project-rename OLD NEW [--force]` | Change a project's key, e.g. `AB` to `AUTOBAHN`. Task refs change with it (`AB-12` becomes `AUTOBAHN-12`). The old key stays an alias: `AB` and `AB-12` keep resolving everywhere, and responses use the new key. Refused if NEW is in use as a key or former key, or while a task in the project holds a live lease (the error names them) unless `--force`. Text mentioning old refs, git branches (work continues on the handoff's `task/ab-12`), client job records and external config are not rewritten. See "Renaming a project" in the design doc. |
| `project-merge SOURCE DEST [--workstream SLUG] [--doc-prefix PREFIX] [--force-training] [--dry-run]` | Move SOURCE's tasks, docs, workstreams, events, usage and synced journal entries into DEST (the entries are deleted instead if DEST has a synced journal), and leave SOURCE empty and `done` under the key `SOURCE_MERGED`. Moved tasks get new numbers; `SOURCE-N` keeps resolving everywhere, to the moved task, and `SOURCE` to DEST. Docs move under `--doc-prefix` (default: SOURCE in lower case). `--workstream` is for moved tasks that have none. Refused while a task in SOURCE holds a live lease or has an attempt group that can still run jobs, across customers, on a doc path that is taken, and when the effective training settings differ unless `--force-training`. There is no undo: upgrade the server, back up the database, and run it with `--dry-run` first, which prints the rows changed per table and the new refs, applies pending migrations, fills the doc search index if an upgrade left it empty, and changes nothing else. Before the merge, remove SOURCE from client.toml's `[resume.projects]` and from `maintain` timers. If SOURCE is in an exclusion list (`AUTOBAHN_METRICS_EXCLUDE_PROJECTS`, `AUTOBAHN_UI_EXCLUDE_PROJECTS`), the merge hides DEST too. See "Merging a project into another" in the design doc. |
| `export DIR [--commit]` | Write every doc's current version to `DIR` as markdown and optionally commit it. |
| `training-opt-in CUSTOMER [--off]` | Opt a customer in to (or out of) training, the default for its projects. Attempt prompts, trajectories and diffs are stored only for projects whose effective setting is in (see `project-training`). |
| `project-training PROJECT in\|out\|inherit` | Set a project's training setting, overriding its customer's in either direction; `inherit` follows the customer. PROJECT may be a former key. Prints the effective value and where it comes from. `get_project` and `list_projects` show the same as `training` and `training_source`. |
| `training-export DIR [--exclude-model GLOB]... [--label-map-file FILE] [--map-label OLD=NEW]...` | Write reviewed attempts from opted-in projects to `DIR` as JSONL for SFT and DPO. Flags records whose served model differs from the requested one, and renames model labels from `/etc/autobahn/label-map` or FILE. See the design doc. |
| `training-backfill-usage` | Fill token, turn and timing columns of attempts that have a stored trajectory and no usage yet. `GET /metrics` (no token; see the design doc) serves them as Prometheus text. |
| `attempt-backfill-usage --jobs-dir DIR \| --jsonl FILE [--dry-run] [--print-jsonl]` | Fill token and turn usage on attempts that currently have none, matching each job id to its attempt (`attempts.job_id`, falling back to `handoffs.session_id` when `job_id` is NULL). Reads either saved `<DIR>/<job-id>/worker.log` (or `trajectory/stdout.jsonl`) files as `antigravity-stream-json`, or a JSON-lines file (`-` for stdin, e.g. piped over SSH) of `{job, model, conversation_id, duration_seconds, turns, usage}` (`turns` may also be inside `usage`; records without `turns` print a warning because `turns` cannot be refilled later). With `--jobs-dir DIR --print-jsonl`, prints those JSON-lines records (counts and ids only, no transcript text) to stdout without opening the database, for piping to `--jsonl -` on the server. Refuses to overwrite attempts that already have usage recorded, skips any record with negative or over-limit counts (so it can be corrected and rerun), warns when the record's model differs from the attempt's, is safe to repeat, and records a `usage_backfilled` event per filled attempt. Run with `--dry-run` first. |
| `memory-approve ID... [--user HANDLE] [--scope ...] [--project ...] [--allow-similar --distinct-reason ...]` | Approve (activate) one or more proposed memories on the local database as a human actor (`--user` defaults to `AUTOBAHN_ADMIN_BY`, `SUDO_USER` or `USER` when it matches a user handle). Records `memory_activated` with route `autobahn-admin`, so each activation appears in the 14-day audit notice. |
| `memory-retract ID... --reason TEXT [--user HANDLE]` | Retract one or more active or proposed memories on the local database as a human actor. Refuses already-superseded memories. |
| `memory-retract-actor HANDLE [--agent NAME] --since RFC3339 --reason TEXT [--user HANDLE]` | Retract every `active` and `proposed` memory authored by the named actor at or after `--since` in one transaction, and list any `superseded` memories authored by that actor without mutating their `superseded_by` chain links. |
| `memory-impact ID [--json]` | Audit the downstream impact of a memory in any status (`active`, `proposed`, `superseded` or `retracted`): every attempt that received it (`delivered = 1`, with task ref, worker, model, latest review verdict and training eligibility) and every second-order memory created at or after the first affected attempt's start time from an affected task or actor. |

## Web UI

`serve` also serves read-only status pages. Open `http://<host>:7400/` in a
browser: on the server itself `http://localhost:7400/`, and from another
machine a name listed in `--allowed-host` (`AUTOBAHN_ALLOWED_HOSTS`) or the
server's IP address. A request with any other `Host` gets 403. There is no
login and no token. The Host check blocks DNS rebinding from a browser; it
does not limit which clients can read. Any client that can connect to the
listen address can read every page (for example by sending the server's IP
as Host). Limit access with the listen address or a firewall.

| Page | Shows |
|---|---|
| `/` | Every project: a status badge naming the reason (needs you, with lead, moving, waiting, ready, quiet, or the project's own status), open tasks by state (open proposed tasks left out), proposed tasks, open research flags, attention items, last activity as a relative time, notional spend over the period (`?days=N`, default 30); a "Recent memory activations" table (last 14 days, omitting descriptions for `user`-scoped activations) when any `owner` or `user` memory became active; heatmaps of events, completed tasks and spend per day across the listed projects |
| `/p/KEY` | The project's pipeline: what waits on you (open questions, also on closed tasks) and what is blocked, then its open tasks by stage, inbox to merge, with a stage's whole list under `?stage=`; the board by state under `?view=board`, or with `?state=` or `?proposed=` (an Inbox column of open proposed tasks first, all of them under `?proposed=true`); workstreams, a one-line usage summary for the period (`?days=N`) that links to `/usage?project=KEY`, the last 5 events as summaries with a link to `/activity?project=KEY`, and docs |
| `/pipeline?days=N` | Every project's pipeline in one table: its open tasks counted by stage (each count links to that stage on `/p/KEY`) and the tasks done in the period, and under each project the tasks that wait on you, are measuring, in review, to merge or under development |
| `/p/KEY/about` | The project summary, rendered as markdown; linked from `/p/KEY` when there is one |
| `/inbox` | Open owner questions and to-dos to answer; "Problems" (lead alerts and failed notifications) when there are any; proposed tasks, newest first, research flags left out, each with Accept and Decline for a signed-in owner who may accept; open research flags as a count per project |
| `/leads` | Each project's lead, grouped by state (needs a lead, held, expired, off, quiet), with holder, expiry and demand; the registered clients with their projects, tags, last seen and state; a link to `/accounts` |
| `/accounts` | Each client's subscriptions, one table per client: a state badge (running, paused, unlimited, unknown) with its reason, a bar of used against allowed against 100%, the share, pacing and phase, the burn window, the reset, the reading's age and the workers and lead projects that route to it; stale clients and readings are marked with the reason. Only the clients whose budget the viewer may read: their owner's, or every one for an admin |
| `/t/KEY-N` | A task: Accept and Decline when it is proposed and a signed-in owner who may accept reads it; body, acceptance, handoffs, attempts and reviews with each attempt's tokens and cost, usage, history |
| `/d/KEY/path` | A project doc |
| `/activity?hours=N&project=KEY` | The catch-up feed for the last N hours (default 24, at most 720; 6 h, 24 h, 3 d, 7 d and 30 d linked), the newest 1000 events, events of proposed tasks left out, grouped under Today, Yesterday and the date, each as an age and a one-line summary with its JSON in a closed box; a window with more than 20,000 events is shown only up to the 20,000th, and the page says so. `?project=KEY` narrows the feed to one project and names the filter with a link that clears it; an unknown or hidden key gives a note and no events. After the feed, the recent memory activations (last 14 days), under `?project=KEY` only that project's |
| `/usage?days=N&project=KEY` | Notional spend over the last N days (default 30; 7, 90 and 365 linked) by project, by kind (worker attempts, reviews, lead sessions, unattributed lead), by model and worker, per day, and the top tasks; the three heatmaps; the model scorecard; how the figures are counted, in one closed "How these numbers are counted" box. `?project=KEY` narrows every figure to one project, names the filter with a link that clears it, and keeps it in the period links; an unknown or hidden key gives a note and no figures |

`/overview.json?days=N`, `/pipeline.json?days=N`, `/inbox.json`,
`/leads.json`, `/accounts.json`, `/activity.json?hours=N&project=KEY`, `/p/KEY/about.json`, `/d.json/KEY/path`,
`/usage.json?days=N&project=KEY`, `/heatmaps.json` and
`/p/KEY/usage.json?days=N` serve the same data as JSON,
under the same Host check; `/p/KEY/usage.json` is one project's figures and
heatmaps, which `/usage?project=KEY` shows and the project page does not. Every
page except the task page is drawn by JavaScript in the browser, so it needs
JavaScript enabled. `/`, `/pipeline`, `/inbox`, `/leads`, `/accounts`, `/activity`,
`/usage`, `/p/KEY`, `/p/KEY/about` and `/d/KEY/path` are served by the Svelte app in `web/`; the
task page is an askama template in `crates/autobahn-server/templates/web/` (see
"Web UI development" below). Costs are notional (the agent's figure at list
prices). Lead-session usage counts only from server 0.1.20 on, and only sessions
that called `record_lead_usage`. The charts are drawn by Chart.js 4.6.3, bundled
from the npm copy in `web/` (`web/src/lib/UsageChart.svelte`). The heatmaps on
`/` and `/usage` are drawn by `web/src/lib/Heatmap.svelte`.

The UI makes two kinds of change: answering an owner question on `/inbox`
(see "Web sign-in" below), and, for a signed-in owner whose actor may
accept (`can_accept`, not held), accepting or declining a proposed task on
`/inbox` or on its page. Accept takes a target state (`backlog` or `ready`)
and an optional priority; Decline takes a one-line reason, recorded as a
progress note before the decline, as a lead records one. Both are refused
when the task changed since the page was rendered, and the page then shows
the task as it is now. They call the same code as the MCP tools
`accept_task` and `update_task`, which agents and tokens keep using: the
web routes take only a sign-in session. A research flag has no controls (a
lead answers it with the `research` skill), nor has a task already done or
declined.

The server holds every customer's projects, so hide the ones that should not be
shown with `--ui-exclude-project KEY` (repeatable, comma-separated) or
`AUTOBAHN_UI_EXCLUDE_PROJECTS=KEY1,KEY2`. A hidden project is left out of every
list, usage total and heatmap, and its pages answer 404. When neither is set,
the UI hides the projects in the `/metrics` exclusion list; set
`AUTOBAHN_UI_EXCLUDE_PROJECTS=` (empty) to hide none. See "Web UI" in
`docs/design.md`.

### Web sign-in

The UI's writes are answering an owner question on `/inbox`, and, signed in
only, accepting or declining a proposed task. Answering without further
setup needs an answer token, minted with
`autobahn-admin token-create <handle> --answer` and pasted once on
`/inbox/token`, which keeps it in the browser's `localStorage`. With sign-in
configured (AB-3948) the browser holds no token: the person signs in with an
OpenID Connect provider (Google), and the server sets an `HttpOnly`,
`SameSite=Strict`, `Secure` cookie holding an opaque session id. The session
answers exactly where an answer token does, and the answer is recorded as
the mapped person. Bearer tokens are untouched: agents, MCP and API clients
authenticate as before.

Pass `serve` a `--config FILE` (env `AUTOBAHN_SERVER_CONFIG`; an empty value
counts as unset). `AUTOBAHN_CONFIG` is the client's variable, not the
server's. For example:

```toml
# The origin the owner's browser uses: https, a host and an optional port,
# no path and no trailing '/'. Secure cookies need HTTPS here; serve speaks
# plain HTTP, so terminate TLS in the front end (Caddy, nginx) that proxies
# to it, and list its hostname in --allowed-host.
public_origin = "https://autobahn.example.test"

[oidc]
issuer = "https://accounts.google.com"
client_id = "...apps.googleusercontent.com"
# Holds the OAuth client secret and nothing else. Owned by the user serve
# runs as (`autobahn` in the package), mode 0600, outside any repository;
# serve refuses a file group or others can read.
client_secret_file = "/etc/autobahn/oidc-client-secret"

[session]
ttl_hours = 168                              # how long a sign-in lasts
# Sessions (hashed ids only, mode 0600) survive a restart with this set;
# without it a restart signs everyone out. The directory must be writable
# by the service user: the package's /var/lib/autobahn is.
state_file = "/var/lib/autobahn/sessions"

# Who may sign in: every other account gets a refusal and no session.
# `actor` is the handle of the user's human actor (user-add); answers are
# recorded as that person. Emails match without regard to case.
[[web.users]]
email = "owner@example.test"
actor = "alice"
```

`public_origin` and `issuer` must be `https` unless their host is loopback
(`localhost`, `127.0.0.1`, `[::1]`), and `cookie_secure = false`, which
drops `Secure` from the cookies, is refused unless `public_origin` is
loopback. `serve` warns at startup about a `[[web.users]]` actor that names
no user with a human actor; such a person is refused at sign-in.

With the Debian package, which runs `serve` as the user `autobahn` under
`ProtectSystem=strict` (so only `/var/lib/autobahn` is writable), set it up
in this order:

```sh
# 1. The client secret, readable by the service user only.
sudo install -o autobahn -g autobahn -m 0600 secret /etc/autobahn/oidc-client-secret
# 2. The config file above, readable by the service user, writable by root.
sudo install -o root -g autobahn -m 0640 server.toml /etc/autobahn/server.toml
# 3. Point serve at it. In the same file, list the host of public_origin in
#    AUTOBAHN_ALLOWED_HOSTS, or every page answers 403 through the proxy.
echo 'AUTOBAHN_SERVER_CONFIG=/etc/autobahn/server.toml' | sudo tee -a /etc/autobahn/server.env
# 4. Restart, and check that it started with sign-in on.
sudo systemctl restart autobahn-server
sleep 3
sudo journalctl -u autobahn-server --since '-10s' | grep 'web sign-in enabled'
systemctl is-active autobahn-server
```

Delete the file `secret` once it is installed. If the service does not
start, `sudo journalctl -u autobahn-server` names the file or the setting it
refused; until the config is right, remove the line from `server.env` and
restart to go back to the pasted token.

Register the OAuth client with the provider as a web application whose
authorized redirect URI is `public_origin` + `/api/oidc/callback`, here
`https://autobahn.example.test/api/oidc/callback`; the server builds the URI
the same way, so the two must match. The server fetches the provider's
discovery document and keys and exchanges each sign-in's code server to
server, so it must reach the issuer over HTTPS. `GET /api/oidc/login` starts
a sign-in (the inbox links to it), and `POST /api/logout` ends the session.

With the config set, `/inbox` and `/inbox/token` show who is signed in, the
token paste form is hidden, and the inbox answers only with the session: an
answer token stored in the browser from before is never sent, and both
pages delete it. Without `--config` nothing else changes: the sign-in
routes stay unrouted and the token page works as before, so the change
deploys safely before the config exists. The data of `/inbox` and
`/inbox/token` (and `/inbox.json`) gains `"auth": null`, and startup logs
one line saying sign-in is off. To remove a person, delete their
`[[web.users]]` entry and restart; their saved sessions are dropped on
load. Reads stay as they are: pages are served without a login, under the
Host check above.

### Research pages

With `--researcher-url URL` or `AUTOBAHN_RESEARCHER_URL=URL`, `serve` also
shows what the research tool has found. URL is the address a `researcher serve`
of 0.9.5 or later listens on (see [Research tool](#research-tool)), with a
scheme and host and no path, for example `http://127.0.0.1:8095`. For the
tool's Debian package, use `http://` and the `LISTEN` value in
`/etc/researcher/serve.env`; if that is `0.0.0.0`, use the host's own address.
The tool needs its profiles directory and a judge model, from its instance
directory (`researcher --instance DIR serve`) or from `--profiles` and
`serve --model`.

The server reads the tool's JSON API and adds the state of each flag's task.
An invalid or empty value stops the server from starting; `0.0.0.0` and
link-local addresses are refused. Plain `http` to another host works and logs
a warning.

| Page | Shows |
|---|---|
| `/research` | Papers and flags per day as heatmaps, flag totals, the status of the judge, the daily run and the PDF mirror, and the flag table |
| `/research/day/YYYY-MM-DD` | The strong and weak flags of papers submitted that day, by profile |
| `/research/papers` | Stored papers, newest first, with filters (deleted and untitled ones left out) |
| `/research/papers/ID` | One paper, its verdicts, the tasks filed from it and their feedback; ID is an arXiv id with no version |
| `/research/digest` | One day's digest, the latest unless `?date=YYYY-MM-DD` is given, or with `?mode=pending` the flags not yet in any digest |
| `/research/feedback` | Per profile, how many flags were marked relevant or not, and the reasons given |

The same URL serves two MCP tools, for leads and workers who want the arXiv
corpus mid-task. `search_papers` searches the titles and abstracts of the
papers the tool has harvested, and `get_paper` returns a paper's text, in
parts of at most 50,000 characters, fetching and extracting its PDF the first
time it is asked for. That needs `researcher serve` 0.9.11 or later with
`--mirror`. Without `--researcher-url` both tools answer `not_configured`.
The tools use the MCP token like every other tool; the researcher's API has
none, so keep its listen address reachable only from this server and the
hosts that need it.

Each page has a JSON version: `/research.json`,
`/research/day.json/YYYY-MM-DD`, `/research/papers.json`,
`/research/papers.json/ID`, `/research/digest.json` and
`/research/feedback.json`. The Host check applies as on every page, and the
verdicts and tasks of a hidden project are left out. Papers are not hidden, and
neither is run status: `/research` shows the judge's progress over all profiles
and the URL of its model server.

Without the setting the pages do not exist and the navigation has no Research
link. With it, they return 503 when the tool cannot be reached, is busy or has
no judge model (the feedback page needs none), 504 when it is too slow, and 502
when it fails. The rest of the UI is not affected. The design is in
`docs/research-portal.md`.

### Push notifications

The owner can be told when a lead files an owner question, without watching
the inbox. Set either or both:

- `--notify-command PROGRAM` or `AUTOBAHN_NOTIFY_COMMAND=PROGRAM`: the server
  runs `PROGRAM` with no shell and no arguments, with the notification as
  JSON on stdin. Exit 0 means sent; it is killed after 10 seconds, and its
  output is logged. A small script can forward it to any push service.
- `--notify-url URL` or `AUTOBAHN_NOTIFY_URL=URL`: the server POSTs the JSON
  to `URL`. A 2xx status means sent.

Also:

- `--public-url URL` or `AUTOBAHN_PUBLIC_URL=URL`: the server's address as
  the owner's browser reaches it, for example `https://autobahn.example`. The
  link in a notification starts with it; without it the link is a path such
  as `/inbox#AB-12-q1`.
- `--notify-payload minimal` or `AUTOBAHN_NOTIFY_PAYLOAD=minimal`: send only
  `kind`, `project`, `task` and `url`. The default, `full`, also sends the
  task title and, for each question, its first 200 characters, its option
  labels and the recommendation, but never its context.

Questions asked on one project within 2 minutes go out as one notification,
2 minutes after the first. A failed delivery is retried after 1, 5 and 30
minutes; after that the notification is marked failed and listed under
"Problems" on `/inbox`. With neither flag set, notifications are
recorded only, and the inbox shows the questions as always. Example:

```json
{"kind": "owner_question", "project": "AB", "task": "AB-12",
 "title": "Pick a database",
 "questions": [{"id": "AB-12#q1", "task": "AB-12",
                "question": "Postgres or SQLite?",
                "options": ["a: Postgres", "b: SQLite"],
                "recommendation": "b"}],
 "url": "https://autobahn.example/inbox#AB-12-q1"}
```

See "Push notifications" in `docs/design.md`.

### Lead placement alerts

autobahn-client services register their capability tags with the server,
and a project's lead settings (`update_project`'s `lead`: `enabled`,
`requires`, `allow_merge`, `allow_release`) say whether and where an
automatic lead runs and what it may do. When a project with `lead.enabled`
needs a lead, holds no lead lease and has no capable client alive for
`--no-lead-alert-minutes` (`AUTOBAHN_NO_LEAD_ALERT_MINUTES`, default 30),
the server lists an alert in the inbox's Problems section and sends a
`lead_alert` notification, once per project, with the channels above. The
alert clears itself when a capable client is alive again or the demand ends.
See "Client registry and lead placement" in `docs/design.md`.

## JSON API

All routes need `Authorization: Bearer <token>`.

| Route | Returns |
|---|---|
| `GET /api/me` | Caller and visible customers |
| `GET /api/projects?customer=&include_inactive=` | Projects |
| `GET /api/projects/{KEY}` | Project brief |
| `GET /api/projects/{KEY}/workstreams` | The project's workstreams with open and done task counts |
| `GET /api/tasks?query=&project=&customer=&states=a,b&all=&mine=&workstream=&label=&proposed=&limit=` | Tasks (`workstream=` with an empty value: tasks with no workstream; `proposed=true` only proposed tasks, `proposed=false` only tasks that are not, omitted both) |
| `GET /api/tasks/{KEY-N}` | Task, latest handoff and history |
| `GET /api/tasks/{KEY-N}/handoffs?limit=` | Handoffs, newest first |
| `GET /api/docs?customer=&project=` | Doc index |
| `GET /api/docs/read?project=&customer=&path=&version=` | One doc |
| `GET /api/search?q=&customer=&project=&sources=&limit=` | Knowledge search hits across docs, task handoffs, review findings and synced journal entries (`sources` comma-separated `doc`, `handoff`, `review`, `journal`; default all) |
| `GET /api/memories/context?surface=&task=&project=&repo=&max_bytes=&max_items=` | The shared memories to deliver for a task (`surface` `pickup` or `dispatch`) or a checkout (`sync`, with `project` or `repo`) |
| `GET /api/activity?customer=&project=&limit=` | Events, newest first |
| `GET /api/attention?project=` | What is waiting on a person, across visible projects |
| `GET /api/stuck?project=&include_cleared=` | The stuck-state scan's last run, open findings and silences (`docs/stuck-scan.md`) |
| `GET /api/catchup?since=&after_event=&projects=&limit=` | Events in a window (RFC 3339 `since`, an event id `after_event`, comma-separated project keys), oldest first, and current lease holders |
| `GET /api/projects/{KEY}/journal` | The project's `repo`, the repository and commit of its last journal sync, and each stored entry's path and sha256 |
| `POST /api/projects/{KEY}/journal` | Replace the project's journal entries (`autobahn-client journal-sync` calls this; refused for a held actor; body up to 48 MiB) |
| `POST /api/attempts` | Record a worker run (autobahn-client calls this; body up to 48 MiB) |

## Debian package

`autobahn-server` builds as a `.deb` with cargo-deb. On a Debian host:

```sh
cargo build --release -p autobahn-server
cargo deb -p autobahn-server --no-build
```

From macOS, cross-build with cargo-zigbuild against glibc 2.39, the floor the
package declares:

```sh
cargo zigbuild --release -p autobahn-server --target x86_64-unknown-linux-gnu.2.39
cargo deb -p autobahn-server --target x86_64-unknown-linux-gnu --no-build --no-strip
```

The package installs:

| Path | What |
|---|---|
| `/usr/bin/autobahn-server` | The server binary |
| `/usr/sbin/autobahn-admin` | Runs an admin command (`user-add`, `token-create`, ...) as the service user against the service's database |
| `/usr/lib/systemd/system/autobahn-server.service` | The unit, enabled and started on install |

The postinst creates the `autobahn` system user. systemd creates
`/var/lib/autobahn`, which holds `autobahn.db`. Without further
configuration the service listens on `127.0.0.1:7400`. Host settings go in
`/etc/autobahn/server.env`, which the package does not ship, so an upgrade
never overwrites it:

```sh
AUTOBAHN_LISTEN=0.0.0.0:7400
AUTOBAHN_ALLOWED_HOSTS=autobahn,autobahn.localdomain
AUTOBAHN_METRICS_EXCLUDE_PROJECTS=KEY1,KEY2
AUTOBAHN_UI_EXCLUDE_PROJECTS=KEY1,KEY2
AUTOBAHN_RESEARCHER_URL=http://127.0.0.1:8095
AUTOBAHN_NOTIFY_COMMAND=/usr/local/bin/autobahn-notify
AUTOBAHN_PUBLIC_URL=https://autobahn.example
```

`AUTOBAHN_ALLOWED_HOSTS` is the `--allowed-host` list above.
`AUTOBAHN_METRICS_EXCLUDE_PROJECTS` lists project keys left out of
`GET /metrics`, which needs no token (see `docs/design.md`).
`AUTOBAHN_UI_EXCLUDE_PROJECTS` lists project keys the web UI hides; unset,
it is the metrics list.
`AUTOBAHN_RESEARCHER_URL` turns on the [research pages](#research-pages);
leave the line out when there is no `researcher serve`, since an empty value
stops the server from starting.
`AUTOBAHN_NOTIFY_COMMAND`, `AUTOBAHN_NOTIFY_URL` and `AUTOBAHN_PUBLIC_URL` are
the [push notification](#push-notifications) settings. The unit's sandbox
applies to the notify command: keep it outside `/home`, and it can write only
under `/var/lib/autobahn`.

The server speaks plain HTTP. On `0.0.0.0`, bearer tokens cross the network
in cleartext, so listen there only on a trusted LAN or put a TLS-terminating
proxy in front.

Admin commands, on the server host:

```sh
sudo autobahn-admin user-add brian --name "Brian" --admin
sudo autobahn-admin token-create brian --agent claude-code --label laptop
```

`export` and `training-export` take, as their first argument, an absolute
`DIR` that the `autobahn` user can write, and the files they write are owned
by `autobahn`.

`apt purge autobahn-server` leaves `/var/lib/autobahn` (the database,
including token records), `/etc/autobahn` and the `autobahn` user and group.
Remove them by hand to delete the data.

Once rack-ci's configuration on delta lists `brayniac/autobahn` with
`release = true`, a `v*` tag builds the package on rack-ci (`.rack-ci.toml`,
`.rack-release.sh`) and publishes it to the rack's internal apt repository.
The same tag builds and publishes the research tool's package when its
version is not published yet.

## Research tool

`crates/researcher` harvests arXiv metadata into its own SQLite database,
judges new papers against research profiles with a local model, and, when
configured to, files each paper it flags as a `research-flag` task through
this server's `/mcp` endpoint (`create_task`, `get_task`, `search_tasks`,
`update_task`). Its [README](crates/researcher/README.md) covers running it,
its configuration and its package. Real profiles are kept outside this
repository; `crates/researcher/profiles/examples/` has made-up ones.

It is released apart from the server:

- It has its own version, in `crates/researcher/Cargo.toml`. A `v*` tag
  builds `researcher_<version>-1_amd64.deb` only when the apt repository does
  not have that version, so a change to the tool ships only if its pull
  request raises the version.
- Installing or upgrading `autobahn-server` enables and restarts its service.
  The `researcher` package leaves its units disabled on install and does not
  restart them on upgrade: a new version can migrate the tool's database, an
  older binary cannot open it afterwards, and so the units must be stopped
  and the database copied before the upgrade.

## Development

```sh
cargo test --workspace --exclude researcher
cargo test -p researcher
bash crates/researcher/tests/scripts.sh
cargo clippy --workspace --all-targets
```

rack-ci runs the research tool's tests in a check of their own
(`.rack-ci.toml`, `[checks.researcher]`). `crates/researcher/tests/contract.rs`
runs the tool against the server, so a change to the four tools it calls can
fail there.

These need no Node: the web UI's built files are committed in
`crates/autobahn-server/web-dist/` and embedded by `build.rs`.

### Web UI development

The web UI's source is in `web/` (Svelte, Vite, TypeScript). Changing it
needs the Node version in `web/.nvmrc` (26.15.0; `nvm use` picks it up) and
npm 11.21 or later in the 11 line:

```sh
cd web
npm ci              # install exactly package-lock.json
npm run build       # rebuild crates/autobahn-server/web-dist/; commit the result
npm test            # vitest
npm run check       # svelte-check
npm run lint        # eslint and prettier --check
npm run format      # prettier --write
npm run ci          # everything CI runs, including the web-dist comparison
```

Commit `web-dist/` with the source change; CI fails if the committed build
differs from what the source builds. After changing a page's data struct in
`crates/autobahn-server/src/web/app.rs`, regenerate the TypeScript types
with `UPDATE_TS_BINDINGS=1 cargo test -p autobahn-server --lib ts_bindings`.
See `docs/journal/2026-12-10-web-ui-svelte.md`.

## License

Licensed under either of the [Apache License, Version 2.0](LICENSE-APACHE) or
the [MIT license](LICENSE-MIT), at your option. Unless you explicitly state
otherwise, any contribution intentionally submitted for inclusion in this work
by you, as defined in the Apache-2.0 license, shall be dual licensed as above,
without any additional terms or conditions.
