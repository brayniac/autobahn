# Connecting agents

How to connect Claude Code, Antigravity, Codex and pi on a machine to the autobahn
server, and how to use autobahn from them once connected. For running the
server, see the README's "Debian package" section.

## What an agent needs

Each agent profile needs three things:

| Piece | What it is |
|---|---|
| `autobahn` MCP server | The shared server over HTTP (`http://autobahn:7400/mcp`): tasks, leases, handoffs, docs, history |
| `autobahn-client` MCP server | A stdio process on the agent's machine: git checkpoint and pickup, and dispatch of headless workers |
| The `autobahn` and `delegate` skills | The procedures the agent follows: `autobahn` to pick up, checkpoint and hand off; `delegate` to dispatch a task to a headless worker and review the result |

Both MCP servers authenticate with a bearer token. A token belongs to one
autobahn user acting through one agent (`claude-code`, `antigravity`, `codex`
or `pi`), and its label records which machine and profile holds it. Give each
profile its own token, so one can be revoked without touching the others.

## Before you start

- A checkout of this repository on the machine. The skills are installed
  from it.
- `autobahn-client` on `PATH`:
  `cargo install --path crates/autobahn-client`
- SSH to the server host (`autobahn`), with passwordless sudo for
  `autobahn-admin`, which the script runs without a terminal.
- An autobahn user for you on the server
  (`sudo autobahn-admin user-add <handle> --name <name>`).

## Connecting a profile

`scripts/connect-agent` does all three steps for one agent profile. It
creates a token on the server over SSH, registers both MCP servers with it,
and installs the skills. The token goes straight into the agent's config and
is not printed.

```sh
scripts/connect-agent claude <label>
scripts/connect-agent agy <label>
scripts/connect-agent codex <label>
scripts/connect-agent pi <label>
```

`<label>` names the machine and profile, for example `laptop-work`, using
letters, digits, `.`, `_` and `-`. The script reads:

| Variable | Default | Meaning |
|---|---|---|
| `AUTOBAHN_URL` | `http://autobahn:7400` | Server base URL |
| `AUTOBAHN_ADMIN_HOST` | `autobahn` | SSH host that runs `autobahn-admin` |
| `AUTOBAHN_USER` | `$USER` | Your autobahn user handle, which must already exist |
| `AUTOBAHN_CLIENT` | `autobahn-client` on `PATH` | Client binary to register |

Running it again for the same profile replaces the registrations with a new
token and revokes the token the profile had before. The script installs the
skills first and creates the token after, so a failed skill install creates no
token and leaves the previous registrations and token working. If a later
step fails, the script revokes the new token. A failure while replacing the
registrations leaves the profile partly registered, and it needs another run.
For Codex and Claude Code, which remove the old registrations before adding
new ones, a failure also revokes the previous token, but only if neither old
registration remains: for Codex, no `[mcp_servers.autobahn…]` or
`[mcp_servers.autobahn-client…]` table header (subtables included) in
`config.toml` under `CODEX_HOME` (default `~/.codex`); for Claude Code,
neither entry in the profile's user scope. If a remove failed, the old
registration still holds the previous token, which stays valid. For pi and
Antigravity, `pi mcp add` and `agy mcp add` overwrite in place, so a failure
leaves the previous token valid. `autobahn-admin token-list` shows a profile's
tokens, and `token-revoke --id` revokes one left behind.

For Codex the script writes the token with a shell builtin, and for Claude
Code through stdin, so it is not in any process's arguments. Two cases do
put it there while the command runs: the `pi mcp add` and `agy mcp add`
commands, which cannot read it from stdin, and `claude mcp add-json` when the
script runs inside a Claude Code session, which refuses stdin.

For Codex the script also writes two keys that `codex mcp add` has no option
for, directly under each server's table header in `config.toml`:

- `default_tools_approval_mode = "approve"` for both servers. Without it,
  `codex exec -c approval_policy='"never"'` refuses every MCP call with
  `MCP tool call requires approval, but approval policy is never` (AB-69). The
  key is per server and applies to interactive sessions too, so a Codex
  session started with this profile calls every tool on both servers without
  a prompt: `checkpoint` (which pushes), `dispatch` (which starts a configured
  headless worker), and the server's task, project and doc writes. To be
  asked again, set the line to `"prompt"` or delete it; a re-run of the
  script writes it back.
- `env_vars = ["AUTOBAHN_WORKER", "AUTOBAHN_LEAD_UNATTENDED",
  "AUTOBAHN_LEAD_SUBSCRIPTION"]` for `autobahn-client`. Codex passes a stdio
  server only the variables listed there. The client's headless-worker guard
  needs the first (AB-70; see the guard in docs/design.md); when it is unset
  or empty the client applies no guard. The unattended lead's dispatch scope
  needs the other two (AB-3126; docs/design.md, "A lead's dispatch is
  confined to its own subscription"); without them a Codex lead the leads
  loop launched is treated as attended, so its off-subscription dispatches
  warn instead of being refused. A profile connected before AB-3126 lists
  only `AUTOBAHN_WORKER`; re-run `scripts/connect-agent codex` for it.

### Several Claude Code profiles

Claude Code keeps MCP servers in `.claude.json` inside `CLAUDE_CONFIG_DIR`,
or in `~/.claude.json` when `CLAUDE_CONFIG_DIR` is unset. Run the script
once per profile, with `CLAUDE_CONFIG_DIR` set or unset exactly as that
profile starts:

```sh
scripts/connect-agent claude laptop-main                                 # started without CLAUDE_CONFIG_DIR
CLAUDE_CONFIG_DIR=~/.claude-work scripts/connect-agent claude laptop-work
```

`CLAUDE_CONFIG_DIR=~/.claude` is a different profile from an unset
`CLAUDE_CONFIG_DIR`: it reads `~/.claude/.claude.json`, not
`~/.claude.json`.

The script registers both servers at user scope. A local- or project-scope
registration of the same name overrides it in that directory; the script
warns when one does in the directory it runs from.

### Several Codex profiles

Codex keeps its configuration in `CODEX_HOME` (default `~/.codex`). Run the
script once per `CODEX_HOME`. A `codex -p <name>` profile layers
`$CODEX_HOME/<name>.config.toml` over that directory's `config.toml`, so it
gets the MCP servers registered there unless its own file changes them. To
check a profile, run `codex mcp list` with `CODEX_HOME` set or unset as that
profile starts; it lists the servers in that directory's `config.toml`, and
does not show changes made by a `-p` profile's own file.

### pi

pi keeps MCP servers in `mcp.json` inside `PI_CODING_AGENT_DIR` (default
`~/.pi/agent`). Run the script once per value.

pi does not give the MCP servers it starts the id of its session. A lead
session under pi must pass `session_id` to autobahn-client's
`record_lead_usage`: run `echo $PI_SESSION_ID` with pi's shell tool and pass
the result. For a session kept in another directory with `--session-dir` or
the `sessionDir` setting, set `PI_CODING_AGENT_SESSION_DIR` to that directory
in the `env` of autobahn-client's `mcp.json` entry and restart pi.

### Antigravity

Antigravity keeps MCP servers in `~/.gemini/config/mcp_config.json` and
installed plugins under `~/.gemini/config/plugins/`. `scripts/connect-agent agy`
installs `plugins/autobahn-skills` via `agy plugin install` (using its
`.antigravity-plugin/plugin.json` manifest and root `hooks.json`). To load the
plugin live in place from a checkout instead of an installed snapshot, point
`~/.gemini/config/plugins.json` at the checkout's `plugins/` directory:

```json
{
  "entries": [
    { "path": "/path/to/autobahn/plugins", "include_only": ["autobahn-skills"] }
  ]
}
```

## Doing it by hand

The commands the script runs, for connecting without it or finding where
each piece is stored. `$T` is the token, which `token-create` prints once on
stdout.

```sh
T=$(ssh autobahn sudo autobahn-admin token-create <handle> --agent <claude-code|antigravity|codex|pi> --label <label>)
```

Claude Code (user scope; set `CLAUDE_CONFIG_DIR` for a profile that uses
it). Run these from a terminal: inside a Claude Code session, `add-json`
refuses `-`, and the JSON has to be passed as an argument instead.

```sh
claude mcp remove -s user autobahn; claude mcp remove -s user autobahn-client
printf '{"type":"http","url":"http://autobahn:7400/mcp","headers":{"Authorization":"Bearer %s"}}' "$T" \
  | claude mcp add-json -s user autobahn -
printf '{"type":"stdio","command":"%s","args":["--agent","claude-code"],"env":{"AUTOBAHN_TOKEN":"%s","AUTOBAHN_URL":"http://autobahn:7400"}}' \
  "$(command -v autobahn-client)" "$T" | claude mcp add-json -s user autobahn-client -
claude plugin marketplace add /path/to/autobahn
claude plugin install autobahn-skills@autobahn
```

Codex. `codex mcp add` has no option for a static header, the approval mode
or `env_vars`, so those and the client's environment go into `config.toml`
directly. A key cannot be added to a table from later in the file, so the
`sed` lines put the two keys directly under each table's header (BSD `sed`
syntax, as on macOS; GNU `sed` takes `-i` with no argument):

```sh
C=${CODEX_HOME:-$HOME/.codex}
mkdir -p "$C"    # codex refuses to run with a CODEX_HOME that does not exist
codex mcp add autobahn --url http://autobahn:7400/mcp
codex mcp add autobahn-client -- "$(command -v autobahn-client)" --agent codex
sed -i '' '/^\[mcp_servers\.autobahn\]$/a\
default_tools_approval_mode = "approve"
' "$C/config.toml"
sed -i '' '/^\[mcp_servers\.autobahn-client\]$/a\
default_tools_approval_mode = "approve"\
env_vars = ["AUTOBAHN_WORKER", "AUTOBAHN_LEAD_UNATTENDED", "AUTOBAHN_LEAD_SUBSCRIPTION"]
' "$C/config.toml"
printf '\n[mcp_servers.autobahn.http_headers]\nAuthorization = "Bearer %s"\n' "$T" >> "$C/config.toml"
printf '\n[mcp_servers.autobahn-client.env]\nAUTOBAHN_TOKEN = "%s"\nAUTOBAHN_URL = "http://autobahn:7400"\n' "$T" >> "$C/config.toml"
mkdir -p "$C/skills"
ln -sfn /path/to/autobahn/plugins/autobahn-skills/skills/autobahn "$C/skills/autobahn"
ln -sfn /path/to/autobahn/plugins/autobahn-skills/skills/delegate "$C/skills/delegate"
ln -sfn /path/to/autobahn/plugins/autobahn-skills/skills/lead-suspend "$C/skills/lead-suspend"
ln -sfn /path/to/autobahn/plugins/autobahn-skills/skills/lead-resume "$C/skills/lead-resume"
```

A later `codex mcp add autobahn ...` or `codex mcp add autobahn-client ...`
replaces the entry and drops the keys and the table added to it (the two
keys, and `http_headers` or `env`); add them again afterwards.

pi:

```sh
pi mcp add autobahn --url http://autobahn:7400/mcp --header "Authorization=Bearer $T"
pi mcp add autobahn-client --env AUTOBAHN_TOKEN="$T" --env AUTOBAHN_URL=http://autobahn:7400 \
  -- "$(command -v autobahn-client)" --agent pi
pi install /path/to/autobahn
```

Antigravity:

```sh
agy mcp add --header "Authorization: Bearer $T" autobahn http://autobahn:7400/mcp
agy mcp add --env AUTOBAHN_TOKEN="$T" --env AUTOBAHN_URL=http://autobahn:7400 \
  autobahn-client -- "$(command -v autobahn-client)" --agent antigravity
agy plugin install /path/to/autobahn/plugins/autobahn-skills
```

Then `unset T`.

## Checking a connection

| Agent | Command | Expect |
|---|---|---|
| Claude Code | `claude mcp list` | `autobahn` and `autobahn-client` both `Connected` |
| Antigravity | `agy mcp list` and `agy plugin list` | `autobahn` and `autobahn-client` configured; `autobahn-skills` listed |
| pi | `pi mcp list` | `autobahn: connected, 27 tools` and `autobahn-client: connected, 8 tools` |
| Codex | `codex mcp list` | Both servers `enabled`, `autobahn` with `Bearer token` auth. This lists the config and does not connect. |

A 401 from `autobahn` means the token is wrong or revoked.

## Names

| Thing | Name |
|---|---|
| Claude Code marketplace | `autobahn` (this repository's `.claude-plugin/marketplace.json`) |
| Claude Code plugin | installed as `autobahn-skills@autobahn`; its skills use the prefix `au` |
| Antigravity plugin | `autobahn-skills` (`plugins/autobahn-skills/.antigravity-plugin/plugin.json` and `plugins/autobahn-skills/hooks.json`) |
| Skills | `autobahn`, `delegate`, `experiment`, `lead-resume`, `lead-suspend`, `maintain` and `research`; in Claude Code, prefixed with `au:` |
| Skill source | `plugins/autobahn-skills/skills/<name>/SKILL.md` |
| pi package | this repository; the root `package.json` points pi at the skills directory and the notices extension |
| MCP servers | `autobahn` (shared server) and `autobahn-client` (local) |
| Tools in Claude Code | `mcp__autobahn__<tool>` and `mcp__autobahn-client__<tool>` |

The prefix comes from the `name` in `plugins/autobahn-skills/.claude-plugin/plugin.json`;
the install name comes from the marketplace entry.

After a `git pull` that changes the skills:

- Claude Code keeps a copy of each plugin version under
  `plugins/cache/` in the profile. When the pull raises the version in
  `plugin.json`, run `claude plugin update autobahn-skills@autobahn` in
  each profile (with `CLAUDE_CONFIG_DIR=<dir>` for a profile other than
  the default), then start a new session.
- Codex follows the symlinks, so edits to an existing skill take effect.
  When a skill is added, link it by running the `ln` lines above again.
  `scripts/connect-agent codex` also links it, but it replaces the
  profile's token.
- pi records the checkout's path, so a pull is enough.
- Antigravity keeps a copy when installed with `agy plugin install`; re-run
  `agy plugin install /path/to/autobahn/plugins/autobahn-skills` after a pull
  (it replaces the installed copy in place), or use
  `~/.gemini/config/plugins.json` to load from the checkout in place.

## Using it

The agent loads a skill when a request matches its description. It loads
`autobahn` for picking up, resuming or starting a task (references like
`WEB-12`), checkpointing, handing off, or ending a session with work in
progress. It loads `delegate` for dispatching a task to a headless worker,
a dispatched job finishing, or reviewing a worker's attempt. It loads
`lead-suspend` when the person ends a lead session (the session that
dispatches, reviews and merges a project's tasks) or asks for a lead
handoff, and `lead-resume` when they start a lead session from a lead
handoff doc. In Claude Code you can also run them directly with
`/au:autobahn`, `/au:delegate`, `/au:lead-suspend` and `/au:lead-resume`.

A headless worker started by `dispatch` follows its prompt, not these
skills: the job's supervisor holds the task's lease and records the
worker's handoff.

Requests and the tools they lead to. These have been used from Claude Code
and pi. From Codex, pick up, checkpoint with release and `get_task` have been
used in `codex exec`; see "Codex headless" below.

| Request | What the agent does |
|---|---|
| "Create an autobahn project WEB for customer brayniac, named Website" | `create_project` |
| "Add a task to WEB: ..." | `create_task` |
| "What's open in WEB?" | `project_brief` |
| "Pick up WEB-12" | `pickup`: claims the task, fetches and checks out the latest handoff's commit, then reads the handoff |
| "Checkpoint" | `checkpoint`: commits, pushes and records a handoff, keeping the task |
| "Hand off WEB-12" / "I'm stopping for today" | `checkpoint` with `release`: the handoff, then the task goes back to ready |
| "Dispatch WEB-14 to a local worker" | `list_workers`, `dispatch`, then `wait_job` and a review of the result |
| "WEB-12 is done" | `complete` for a task in a git repository (completes it, then deletes its merged branches); `complete_task` otherwise |
| "I'm closing this lead session" | `lead-suspend`: writes the project doc `handoffs/lead-<date>` (not yet used through the skill) |
| "Read the lead handoff and carry on" | `lead-resume`: reviews finished jobs, then makes the listed dispatches (not yet used through the skill) |

A task belongs to a project, and a project to a customer. Create customers
with `sudo autobahn-admin customer-add <slug> --name <name>` and give users
access with `sudo autobahn-admin member-add <slug> <handle>` on the server
host.

Headless workers are configured per machine in
`~/.config/autobahn/client.toml`; see "Headless workers" in the README.
An optional top-level `dispatch_policy` there tells sessions how to choose a
worker. `list_workers` returns it with the workers, read from client.toml at
that call, so an edit needs no reconnect. The MCP instructions tell a
session that was started without `AUTOBAHN_WORKER` set (or with it empty) to
call `list_workers` before dispatching, and hold neither the workers nor the
policy. A dispatched worker's client sees that variable only if its agent
passes it through (see the headless-worker guard in docs/design.md). For
example:

```toml
dispatch_policy = "small tasks whose acceptance criteria name a test go to pi-local; after one rejection, dispatch to claude; mutation-check pi's tests in review"
```

The same client dispatches parked experiment tasks again once their
SystemsLab experiments finish, for the projects listed under
`[resume.projects]` in client.toml, each with the worker to use and the
repository checkout to make the job's worktree from (README, "Experiment
tasks"). It does this while a session's client is connected, so a lead
needs no token in their shell and no timer. A project that is not listed
is not resumed; its lead dispatches a parked task by hand once
`get_experiment` shows every experiment in its handoff's
`autobahn-park: systemslab <id>` lines finished.

### Journals

`search_knowledge` also returns entries of a project repository's
`docs/journal`, with `source` `journal`, once someone has synced them:

```sh
autobahn-client journal-sync --project WEB --repo ~/src/web
```

The command takes a trusted actor's token in `AUTOBAHN_TOKEN` and the server
URL from client.toml or `AUTOBAHN_URL`. It is run by hand for now, so compare
a hit's `commit` with the repository when the age matters. A hit's `status`
tells a `no-go` (tried and rejected) or `superseded` entry from a shipped one.
`read_doc` does not read entries; `git show <commit>:<path>` in a checkout
prints one. See "Journal sync" in docs/design.md.

### Preparing a repository for dispatch

Dispatch sets `CARGO_TARGET_DIR=<job dir>/target` for each worker, so a job's
build output does not mix with another job's. A repository whose instructions
tell agents in a worktree to point `CARGO_TARGET_DIR` (or another
build-output variable) at the main checkout's directories, to avoid a cold
rebuild, defeats that. Jobs on other commits then build into one directory,
and a worker can link a dependency compiled from another job's base; the
failure shows as a compile error in code the change did not touch. Exempt
dispatched workers in those instructions: they can tell from `AUTOBAHN_WORKER`
being set. The worker prompt also tells the worker to keep its
`CARGO_TARGET_DIR`, but a worker can still follow repository instructions that
say the opposite.

### pi-local's model

The `pi-local` worker runs pi against llama-server on port 8081 of the
machine running the client. It currently serves Qwen3.8-27B q8_0 on
llama.cpp b10502, which decodes at about 11 tok/s. A comparison with
Inkling 2 Mini, and the commands for switching to it, are in
`docs/journal/2026-12-02-inkling-vs-qwen-pi-local.md`. pi-local's tests, and
those of both models in replayed pi-local tasks, have passed on unfixed code,
so mutation-check them in review.

### pi against the inference gateway

A worker with `gateway = true` in client.toml gets the URL and token of an
inference gateway endpoint (docs/inference-gateway.md, A2; the `[gateway]` table and
the compatibility rule — upgrade every client that reads client.toml before
it names these keys — are in the README, "Headless workers"). Dispatch
reads the token file and sets `AUTOBAHN_GATEWAY_URL` and
`AUTOBAHN_GATEWAY_TOKEN` in the worker's environment; every worker also
gets `AUTOBAHN_TASK` set to the task's ref.

For pi, the provider lives in `~/.pi/agent/models.json` (shared between
worker and interactive sessions). pi interpolates `$NAME`/`${NAME}` from
the environment in `apiKey` and header values, but copies `baseUrl` unchanged:

```json
{
  "providers": {
    "gateway": {
      "api": "openai-completions",
      "baseUrl": "http://gateway.internal:8080/v1",
      "apiKey": "${AUTOBAHN_GATEWAY_TOKEN}",
      "headers": {
        "X-Autobahn-Job": "!printf %s \"${AUTOBAHN_WORKER:-interactive}\"",
        "X-Autobahn-Task": "!printf %s \"${AUTOBAHN_TASK:-none}\""
      },
      "models": [{"id": "qwen3-coder", "contextWindow": 32768, "maxTokens": 8192}]
    }
  }
}
```

An interactive pi session using this provider needs
`AUTOBAHN_GATEWAY_TOKEN` exported in the shell that starts pi. Without it pi
treats the provider as unconfigured: it sends nothing and prints a message
telling you to use `/login`. Ad-hoc tools read both variables from your
shell:

```sh
export AUTOBAHN_GATEWAY_URL=http://gateway.internal:8080
export AUTOBAHN_GATEWAY_TOKEN="$(cat ~/.config/autobahn/gateway-token)"  # [gateway].token_file
```

- `baseUrl` is the literal endpoint URL from `[gateway].url` plus `/v1`;
  pi does not interpolate it, so a change to `[gateway].url` has to be made
  here too.
- The tagging headers carry the dispatch job id (`X-Autobahn-Job`) and the
  task ref (`X-Autobahn-Task`) to the endpoint (A3). They are commands,
  not `${...}` templates: pi expands `${NAME}` but not `${NAME:-fallback}`
  (its name check rejects the `:-`, and the whole `${...}` would be sent
  literally), and an unset variable resolves to `undefined`, which fails the
  request with "Failed to resolve ... header". A command lets the shell
  expand the fallback, so a request from an interactive session, where
  `AUTOBAHN_WORKER` is unset, is recorded as `interactive` (no job).
- One pi model id has one `contextWindow`, so a model served at two context
  sizes needs two model ids here (A1).

### Codex headless

`codex exec` (codex-cli 0.173.0), from the root of a clone and with a profile
connected by `scripts/connect-agent codex`, can pick up a task, change files
and checkpoint with release with this command (AB-10, rechecked in
AB-69 and AB-73). The profile needs the approval mode the script writes (see
"Connecting a profile"); for a profile whose `config.toml` lacks it
(connected by hand or by an older `scripts/connect-agent`, which also did not
write `env_vars`), re-run the script or add
`-c 'mcp_servers.autobahn.default_tools_approval_mode="approve"'` and
`-c 'mcp_servers.autobahn-client.default_tools_approval_mode="approve"'`.

```sh
codex exec -s workspace-write -c approval_policy='"never"' '<prompt>'
```

The workspace-write sandbox keeps `.git` read-only for the agent's shell
and blocks its network access. `autobahn-client` runs outside the sandbox:
`pickup` creates the task branch (fetching from the remote first) or
switches to an existing local one, and
`checkpoint` commits and pushes. With the command above, a run picked up a
task with no handoff (`pickup` created `task/ab-90` at `origin/main`),
added a file and checkpointed with release (AB-73, thread
01a23968-a403-7382-9b6c-ed749c4030c1). Git commands the agent runs in its
own shell that write `.git` (`git commit`, `git switch`) fail with an
`index.lock` permission error, and `git fetch` fails with
`Could not resolve host`. A prompt that needs them needs
`--add-dir "$PWD/.git"` and `-c 'sandbox_workspace_write.network_access=true'`;
in a git worktree `.git` is a file, and `--add-dir` would have to name
`git rev-parse --git-common-dir` instead (not tried).

Codex sends its session id with every MCP tool call, in the request's
`_meta["x-codex-turn-metadata"].session_id` (also `_meta.threadId` and
`_meta.sessionId`). In a top-level `codex exec` thread it equalled the
`thread_id` of `codex exec --json`'s `thread.started` event, which
`codex exec resume` takes; sub-agent and forked threads were not checked, and
the metadata also has a separate `thread_id`. `autobahn-client` records that
value as the handoff's and the claim's session id, in place of any
`session_id` argument; the argument is used only when the metadata has none
(AB-71). In the tested runs the model passed either no `session_id` or one it
guessed. The model's shell has the value as `CODEX_THREAD_ID`; on 0.173.0 a
stdio MCP server's environment has no `CODEX_*` variable.

Codex also sends its model with every MCP tool call, in the same metadata
(`_meta["x-codex-turn-metadata"].model`; codex-cli 0.173.0 sent
`gpt-6.1-sol` in the capture kept as the `codex_meta` fixture in
crates/autobahn-client/tests/handoff.rs). In the tested runs the model passed
an id it guessed (`gpt-6`, `gpt-6.2`).
`autobahn-client` records the metadata's model as the handoff's and the
claim's model, in place of any `model` argument; the argument is used only
when the metadata has none. An empty `model`, in the metadata or the
argument, counts as none (AB-93).

With the script's `env_vars`, a `codex exec` started with `AUTOBAHN_WORKER`
set gets an `autobahn-client` that refuses `pickup` and `checkpoint` (AB-70;
see the headless-worker guard in docs/design.md).

### Antigravity headless

Antigravity reads MCP servers and plugins from `~/.gemini/config/` for every
session, so a headless `agy -p` worker started by `dispatch` would otherwise
share the interactive profile's `autobahn` and `autobahn-client` MCP servers.
Separate headless workers from the interactive profile in `client.toml` by
passing `--disable-slash-commands` and a session-only `--settings` deny rule:

```toml
command = [
  "agy",
  "--dangerously-skip-permissions",
  "--disable-slash-commands",
  "--settings",
  '{"permissions":{"deny":["mcp(autobahn/*)","mcp(autobahn-client/*)"]}}',
  "--output-format",
  "stream-json",
  "--model",
  "{model}",
  "-p",
  "{prompt}",
]
```

Antigravity evaluates `permissions.deny` ahead of `--dangerously-skip-permissions`,
so every call to `autobahn` or `autobahn-client` MCP tools is denied by the
permission engine while leaving other configured MCP servers (such as
`systemslab`) usable; use `mcp(*)` to deny all MCP tools.
`--disable-slash-commands` keeps `-p` prompts starting with `/` from expanding
skills or slash commands. The `autobahn-skills` notices hook still fires on
worker lifecycle events, and `autobahn-client notices --hook antigravity`
returns `{}` immediately without reading or consuming notices when
`AUTOBAHN_WORKER` is set. `settings.json` has no key to disable MCP server
startup or plugins, so the configured servers still connect and list their tool
names in the prompt even though calls to them are denied.

### Antigravity as a worker: what was tried

From the AB-79 progress notes of 2026-12-14. Account: the owner's personal
Google account, signed in with `agy login`; no API key is set or passed, and
`billing = "subscription"` in client.toml.

- Interactive-equivalent round trip (AB-533): `agy -p` on Gemini 4 Hydrogen
  (High), with the `autobahn` and `autobahn-client` MCP servers registered,
  picked up a test task, committed and checkpointed with a handoff as
  `<user>/antigravity`. A Claude Code pickup received that commit and handoff.
  The agy MCP config was emptied afterwards and the test token revoked.
- Headless workers: agy-neon, agy-carbon and agy-hydrogen, each at the `-high`
  tier, with the agy binary given by absolute path and a worker token
  (`<user>/agy-worker`). On 2026-12-14 the agy MCP config was empty, so a
  headless agy worker had no autobahn tools and wrote `.autobahn-handoff.md`,
  which the supervisor records. A profile connected with
  `scripts/connect-agent agy` has the servers registered, and headless
  workers then need the deny rule in "Antigravity headless".
- First headless task (AB-534, PR #155) on agy-hydrogen: succeeded in 806 s
  with 228k input, 25.6k output and 16k thinking tokens and 2.05M cache reads.
  The Gemini weekly and five-hour quotas each went from 100% to 99%. A fresh
  review accepted it. The first dispatch of AB-534 was canceled by the lead
  after about 50 s because the base was wrong (#153 not merged); the cancel
  path recorded the attempt, a handoff with the stream tail and released the
  task.

Findings:

- `-p` takes the prompt as its value, so `-p "{prompt}"` must be the last two
  arguments in `command`. The headless docs show no plain-text prompt on
  stdin (only JSON lines with `--input-format stream-json`), so an agy
  worker's prompt is in its arguments, where `pkill -f` can match it, and
  each dispatch warns (AB-2359). Not tested on a machine with agy.
- agy runs commands in zsh under a PTY. A supervisor test that failed under a
  PTY was fixed in AB-544 (PR #181).
- In always-proceed mode (`--dangerously-skip-permissions`) agy gives the
  model browser control, web search, image generation, scheduling and subagent
  tools. The deny rule above covers only autobahn's MCP tools; nothing here
  restricts those built-in tools.
- In the canceled run, agy's `read_file` calls used the job directory path with
  one hyphen dropped (`6b206d92-766314-3509c121` for
  `6b206d92-76631-14-3509c121`), so existing files were reported missing,
  while relative-path shell commands worked. It did not recur in the AB-534
  run that succeeded, so it is intermittent and has not been reproduced.
  Reopen it if a worker reports missing files that exist.
- The interactive MCP round trip (AB-533) recorded the model as the display
  name ("Gemini 4 Hydrogen (High)"): agy sends no model in a tool call's
  `_meta` and sets none in the environment of the MCP server it starts, so the
  `model` argument is the name the model was told. Headless attempts record the
  id; AB-544's attempt has `gemini-4-neon-high`. Since AB-1393 a client
  started with `--agent antigravity` maps what the session gave against
  `agy models` (one `<id>\t<display name>` row per model on stdout, about
  0.9 s; cached for 30 minutes) and records the id, keeping the text as given
  when no single row matches it; `crates/autobahn-client/src/agy_models.rs`
  and `docs/journal/2026-12-19-agy-model-id.md`. The names move: the same
  model shows as "Gemini Hydrogen (High)" on 2026-12-19. A headless agy
  attempt records the stream-json `conversation_id` as its
  `agent_session_id` (AB-1394); `agy --conversation <id>` resumes it.
- agy also routes to Claude models: `agy models` lists
  `claude-opus-5-5-{low,medium,high}` and `claude-sonnet-5-5-{low,medium,high}`,
  on a separate "Claude and GPT models" quota in `agy usage`. `model` may be
  one of those ids (the owner, 2026-12-18).
- Not checked: the exit code after a failed turn and whether the job timeout
  stops a hung run (AB-1396). A transcript trajectory upload (AB-1395) was
  decided on 2026-12-19: no-go, agy attempts stay usage-only until the owner
  approves sending agy transcripts to the server
  (`docs/journal/2026-12-19-agy-trajectory-upload.md`).

## Notices of failed jobs

Nothing reports a failed or timed-out job, or one whose supervisor died,
to the lead unless the lead is in `wait_job` or runs
`autobahn-client notices`. The Claude Code plugin, the Antigravity plugin and
the pi package run `notices` for it.

`autobahn-client notices` reads the job records under
`~/.local/state/autobahn/supervisors/` (or `--state-dir`,
`AUTOBAHN_STATE_DIR`). It needs no token or server. It prints one line for
each of these:

| Reported as | When |
|---|---|
| `failed`, `timed_out`, `canceled`, `start_failed`, `terminated`, `supervisor_lost` | the job ended that way in the last 24 hours, counted from its end and not from a later write of `state.json` |
| `overdue` | the job is still `running` more than 2 minutes after `deadline_ms`, when the supervisor will stop the worker. That is the last progress plus `idle_timeout_minutes`, or a later `extend_job` deadline, and never later than the spawn plus `max_minutes`. Progress and time the machine was suspended move it later. A run in the first second after a wake can still see the old value. |
| `supervisor_gone` | the record is not `done` and no process holds its `supervisor.lock` |
| `release_rejected` | the job is `done`, and a client start renamed its kept `release.pending.json` to `release.rejected.json` in the last 24 hours (by the file's ctime, which the rename sets): the server refused the release, the task was claimed, released, completed or moved since, or the kept file could not be read, so the worker's handoff did not reach the server |

A job whose release got no response ends other than `succeeded`
(`failed`, or the worker's own end such as `timed_out`) with an error
naming `release.pending.json`, and is reported under that end; the next
client start sends the kept release.

A session that was told a job is `supervisor_gone` is not told again when
its recovery ends it `supervisor_lost`. Each line gives the task, the job
id, the worker, the state, the error and the attempt id. The last line tells the lead to handle each job as
`au:delegate` describes: check it with `job_status`, review its attempt,
then re-dispatch the task, take it over, or release it. Nothing is printed
when there is nothing new (or `{}` with `--hook antigravity`). The command
always exits 0, and prints nothing (`{}` with `--hook antigravity`) when
`AUTOBAHN_WORKER` is set, so a dispatched worker is not told about other jobs.

Each notice is printed once per `--session <id>` (default `default`). The
notices already printed for a session are listed in
`<state_dir>/notices/<sha256 of the session id>.seen`. `--all` prints every
current notice and leaves that file alone. A failure the reading profile
already received (below) is not a notice, with or without `--all`.

A job is reported only to the Claude Code profile that dispatched it. At
dispatch the client records `dispatcher.profile` in `state.json`: its
`CLAUDE_CONFIG_DIR`, canonicalised, or `~/.claude` when that is unset. It also
records `dispatcher.client_config` (the client.toml it read) and
`dispatcher.session` and `dispatcher.socket` (its `CLAUDE_CODE_SESSION_ID` and
`CLAUDE_CODE_MESSAGING_SOCKET`). `notices` compares `dispatcher.profile` with
its own profile: `--profile <dir>`, else its `CLAUDE_CONFIG_DIR`, else
`~/.claude`. Claude Code passes the `CLAUDE_CONFIG_DIR` it was started with to
hooks and MCP server processes (tests/fixtures/claude-hook-env.txt). Set
`CLAUDE_CONFIG_DIR` to an absolute path: a relative one resolves against each
process's working directory, so the MCP server and a hook can record different
profiles. A record with no `dispatcher` (written by 0.1.10 or earlier) is not
reported to any profile; read it with `--any-profile`. `--any-profile` reports
jobs of every profile in the state directory.

A failure a profile already received is not reported to it again. When
`job_status`, `wait_job` or `cancel_job` returns a job that ended other than
`succeeded`, the client adds its own profile to `reported_profiles` in the
job's `state.json`, holding the job's `supervisor.lock`, and `notices` run in a
listed profile leaves the job's end out. The profile is named as
`dispatcher.profile` is. `job_status` without a job id returns every job, so it
marks every ended failure it lists. A read by another profile does not affect
the dispatcher's notice. A dispatched worker's own client marks nothing. With
`--any-profile`, the jobs left out are those the reading profile received.
A `release_rejected` notice is reported whether or not the job was read. A
failure no client of this profile has returned is reported. If the lock stays held for 5 seconds the job
is not marked and `notices` reports it.

Within the profile, the dispatching session is told first. A session is the
dispatching session when its id equals the job's `dispatcher.session`, or when
its `CLAUDE_CODE_MESSAGING_SOCKET` equals `dispatcher.socket` (both recorded).
The socket identifies the Claude Code process: a hook and the MCP server of one
process have the same value (tests/fixtures/claude-hook-env.txt). A session id
can change within one process, for example after `/clear`, while the MCP server
keeps the `CLAUDE_CODE_SESSION_ID` it started with; the socket does not change.
That `/clear` behaviour is inferred (a process's environment is fixed at start,
and the socket is named after the Claude Code process id), not captured. A
record with no `dispatcher.socket` matches by session id only. A later Claude
Code process can reuse a socket path (it is named after the process id); the job
is then told to that process at once.

The dispatching session is told as soon as the notice exists. Any other session
in the profile is told only once the notice is 30 minutes old
(`FALLBACK_DELAY` in `notices.rs`) and only if the dispatching session has not
taken it, that is, the key is not in
`<state_dir>/notices/<sha256 of dispatcher.session>.seen` and not in
`<state_dir>/notices/<sha256 of dispatcher.socket>.seen` (written when a session
that matched by socket takes a notice). A `supervisor_lost` notice counts as
taken when `supervisor_gone` for the same job is in one of those markers, so
a lead told of a lost supervisor is not told again when its recovery ends the
job `supervisor_lost` and the rest of the profile does not hear of it
either. The 30 minutes count from when the notice first existed: the job's end
time (`ended_at_ms`, else its last state write) for an ended job, the last state
write for a lost supervisor, the deadline plus the 2-minute grace for
`overdue`, and the rename of the kept release for `release_rejected`. A notice
still reaches someone when the dispatching session ended or was resumed under
another id. A record with no `dispatcher.session` is told to every session in
the profile. `--any-profile` and `--all` ignore the dispatching session.

The Claude Code (`SessionStart`, `UserPromptSubmit`, `Stop`) and Antigravity
(`SessionStart`, `PreInvocation`, `Stop`) hooks read the state directory from
`AUTOBAHN_STATE_DIR`. A Claude Code profile whose client uses another one
(`--state-dir`, for example `~/.local/state/autobahn-work` with
`client-work.toml`) sets `AUTOBAHN_STATE_DIR` in the `env` of that profile's
`settings.json` (for Antigravity, export `AUTOBAHN_STATE_DIR` in the
environment `agy` starts in). client.toml has no state directory key, so
`notices` cannot read it from there.

`--session` can also be set with `AUTOBAHN_SESSION`. `--hook claude` and
`--hook antigravity` read a hook's JSON from stdin and print the hook's JSON
reply. `--hook claude` keys the seen-marker on `session_id` and
`--hook antigravity` keys it on `conversationId`, both ahead of `--session` and
`AUTOBAHN_SESSION`.

At most 15 notices are printed per call; the rest are printed by the next
call. Claude Code replaces hook output over 10,000 characters with a file
path and a preview.

### Claude Code

The plugin (`plugins/autobahn-skills/hooks/hooks.json`, plugin version
0.4.0 and later) runs `autobahn-client notices --hook claude` on three
events:

| Event | What the lead gets |
|---|---|
| `SessionStart` (including `--resume`) | the notices, added to the context |
| `UserPromptSubmit` | the notices, added to the context |
| `Stop` | the stop is blocked once with the notices as the reason, so the lead handles them before going idle |

A notice shown at one event is not shown again in that session, so a
`Stop` block happens once per notice and cannot loop. A `Stop` that
arrives while a stop hook is already active (`stop_hook_active`) is let
through, and anything new waits for the next prompt.

The hooks need an `autobahn-client` released after 0.1.8 on `PATH`; 0.1.8
and earlier have no `notices` subcommand. With an older one, or none, they exit
0 and print nothing. They read `~/.local/state/autobahn` unless
`AUTOBAHN_STATE_DIR` is set in the environment Claude Code runs in; a
state directory set only in the `autobahn-client` MCP registration is not
seen by the hooks. After updating the plugin
(`claude plugin update autobahn-skills@autobahn`), start a new session.

An idle Claude Code session, with no prompt and no turn running, gets no
notice until its next prompt or turn end. These hooks do not start a
turn.

### Antigravity

The plugin's root `plugins/autobahn-skills/hooks.json` runs
`autobahn-client notices --hook antigravity` on three events:

| Event | What the lead gets |
|---|---|
| `SessionStart` | the notices, injected as a `systemMessage` step |
| `PreInvocation` | the notices, injected as a `systemMessage` step at the start of each turn (`invocationNum == 0`; follow-up model calls in the same turn are skipped) |
| `Stop` | `{"decision": "continue", "reason": ...}` on normal completion (`NO_TOOL_CALL`) so the lead handles them before going idle |

A notice shown at one event is not shown again in that `conversationId`. A
`Stop` with `continuationActive: true` or a non-`NO_TOOL_CALL`
`terminationReason` (such as `USER_CANCELED` or `ERROR`) returns `{}` and lets
the turn stop. The hooks need an `autobahn-client` released after 0.1.27 on
`PATH`; with an older one, or none, they exit 0 and print `{}`. Like pi,
Antigravity's notices count as the profile in `CLAUDE_CONFIG_DIR`, else
`~/.claude`, matching the `autobahn-client` MCP server started in the same
environment.

### pi

`pi install /path/to/autobahn` installs the extension
`plugins/autobahn-skills/pi/notices.ts` with the skills. It runs
`autobahn-client notices --session <pi session id>`:

| When | What the lead gets |
|---|---|
| `before_agent_start` | the notices, as a message in the run |
| `agent_before_settle` | the notices, appended; the run continues once |
| every 60 s while the session is idle | the notices, sent with `deliverAs: "followUp"` and `triggerTurn: true`, which starts a turn |

pi's notices count as the profile in pi's `CLAUDE_CONFIG_DIR`, else
`~/.claude`, so the extension reports only that profile's jobs. Set
`AUTOBAHN_CLIENT` to the binary's path if `autobahn-client` is not on
pi's `PATH`. Under `pi -p` the first two work. The timer does not help
there, because pi exits when the run ends.

## Tokens

On the server host:

```sh
sudo autobahn-admin token-create <handle> --agent <agent> --label <label>   # prints the token once
sudo autobahn-admin token-list [--user <handle>] [--all]
sudo autobahn-admin token-list --holders [--user <handle>] [--id <id>]
sudo autobahn-admin token-revoke --label <label>
sudo autobahn-admin token-revoke --id <id>
sudo autobahn-admin token-revoke <token>
sudo autobahn-admin token-revoke --id <id> --when-idle[=<duration>]
```

`token-list` prints a header line, then one tab-separated line per active
token (with `--all`, revoked and expired ones too): its id, user, agent
(`human` for the user's own token), label, and when it was created, last
used, expires and was revoked. Only a dispatched job's token expires. `-`
stands for no label, for a time that has not happened and for no expiry. It
never prints a token. `last used` is updated at most once a minute, so it
can be up to a minute behind.

`token-revoke --label` refuses an empty label, and refuses when more than
one unrevoked token has the label, listing their ids. Revoke those by
`--id`. The script revokes a profile's previous token when it replaces it,
passing the token itself.

`token-list --holders` prints, for each active token, a header line and then
one tab-separated line per lead session or job that holds it: the token's id,
user, agent, label and last use, how long it has been idle (since its last
use, or its creation if never used), the holder (`lead KEY`, `lead KEY/scope`
for a topic lead, `job KEY-N` for a task lease whose session is a dispatched
job's id, `task KEY-N` for another task lease), the session or job id, when
this token last renewed that lease and when the lease expires. A token
renewed a lease when a call made with it took or extended it: `claim_lead`,
`renew_lead` and `record_lead_usage` for a lead lease, `claim_task`,
`log_progress` and `write_handoff` for a task lease. A lease counts only
while it is held and only if this token renewed it in the last 30 minutes,
so a session resumed in a new process with a new token drops off the old
one. A token held by no lease has one line with holder `none`. An attended
session that claims no lead lease, a subagent and a
script all show as `none`: with a recent `last_used` it is still in use by
something the server cannot name; the server sees a session only through its
lease. `--id` limits the report to one token.

`token-revoke --when-idle=<duration>` (with `--id`, `--label` or the token)
revokes the token only if it has not been used for that long: its last use,
or its creation if it was never used, is at least that old. Otherwise it
revokes nothing, prints when the token was last used and the `--holders`
lines for it, and exits with status 3. It exits 0 when it revoked and 1 on
any other error (no such active token, an ambiguous label, a threshold under
5 minutes). The check and the revocation are one write transaction. Because
`last used` can be a minute behind, a use in the minute before the command
may not count; the 5-minute floor keeps that inside the threshold.
An expired token is not in the `--holders` report, so for one the lines are
left out; the status is the same.
`--when-idle` with no value is `--when-idle=30m`. Durations are like `45m`,
`2h` or `1h30m`; write the value with `=`.

Why 30 minutes, bounded from the code, not measured: an automatic lead's
autobahn-client calls the server every 10 minutes (`LEAD_USAGE_INTERVAL`,
`crates/autobahn-client/src/lead_usage.rs`), also while the lead waits on a
background agent. That starts at the session's first `record_lead_usage`
call, which the `lead-resume` skill makes first; a session that never makes
it has no such timer.
`wait_job` on a job calls only the client, not the server. A dispatched job's
supervisor renews its task lease every 10 minutes (`RENEW_EVERY`,
`crates/autobahn-client/src/dispatch.rs`), with the same token its worker has
unless the job has a role.
So a running lead's or job's token is used at least every 10 minutes plus the
time one call takes, and `last used` is at most a minute behind that: about
11 minutes. 30 minutes is well over that and is the lead lease's length, so a
lead that made no call for that long has lost its lease as well. Three cases
to know:

- A lead quiet for more than 2 hours (`LEAD_QUIET_LIMIT`) no longer renews
  its lease, so `--holders` stops naming it, but its client still calls the
  server (`lead_usage_mark`) every 10 minutes while the session is open. Its
  token shows holder `none` with a small idle time, and is not revoked until
  the session ends.
- If a profile's `autobahn` server has a different token from its
  `autobahn-client` server, the first is used only by the lead's own calls,
  which stop while its turn waits on a background agent, for an hour or
  more. For such a token, wait for `--holders` to show no lead, or use a
  threshold above 2 hours 30 minutes.
- A role's token only mints the tokens of its jobs, which then use their
  own. It shows `none` while they run, so 30 minutes can revoke it under a
  running job. The job goes on, but its supervisor cannot mint another token
  if its own is refused. Wait until `job_status` shows no unfinished job of
  the role.

To measure the gap on a server, sample the leases' renewals, which are a
subset of the calls, so the gaps between them bound the gaps between calls:

```sh
while sleep 60; do
  sudo sqlite3 -readonly /var/lib/autobahn/autobahn.db \
    "SELECT strftime('%s','now'), token_id, session_id, last_at \
     FROM token_leases WHERE kind = 'lead'"
done
```

Each change of `last_at` for a token and session is a renewal with that
token; the longest interval between two changes is the gap.

### Rotating a token

1. Mint the new token with `token-create`, with a label of its own.
2. Put it everywhere the old one is: for a lead token the service's env file
   and each Claude Code profile's `autobahn` and `autobahn-client` servers,
   edited by hand; for a worker token the `token_env` variable of the worker
   in client.toml. Do not use `scripts/connect-agent` for a profile here: it
   mints a token of its own and revokes the profile's previous token at once,
   under every session still on it. Restart the client service. Sessions and
   jobs started from now use the new token; those started before hold the old
   one in their environment until they end.
3. See what still holds the old token:
   `token-list --holders --id <old id>`. Leads and jobs are named; `none`
   with a small idle time is an attended session or another caller the
   server cannot name. Restart an attended session, or accept that it will
   get 401 once the token is revoked.
4. Revoke it once idle: `token-revoke --id <old id> --when-idle`. Status 3
   means it is still in use; run it again later, for example:

   ```sh
   until sudo autobahn-admin token-revoke --id <old id> --when-idle; do
     [ $? -eq 3 ] || break
     sleep 600
   done
   ```

   A plain `token-revoke --id <old id>` revokes at once, and every session
   and job still on the token fails its next call.

A job token (a role job's, from `mint_job_token`) is not rotated this way: it
ends with its job.
