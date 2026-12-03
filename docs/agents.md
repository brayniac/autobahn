# Connecting agents

How to connect Claude Code, Codex and pi on a machine to the autobahn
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
autobahn user acting through one agent (`claude-code`, `codex` or `pi`),
and its label records which machine and profile holds it. Give each profile
its own token, so one can be revoked without touching the others.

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
registration still holds the previous token, which stays valid. For pi,
`pi mcp add` overwrites in place, so a failure leaves the previous token
valid. `autobahn-admin token-list` shows a profile's tokens, and
`token-revoke --id` revokes one left behind.

For Codex the script writes the token with a shell builtin, and for Claude
Code through stdin, so it is not in any process's arguments. Two cases do
put it there while the command runs: the `pi mcp add` commands, which cannot
read it from stdin, and `claude mcp add-json` when the script runs inside a
Claude Code session, which refuses stdin.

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

## Doing it by hand

The commands the script runs, for connecting without it or finding where
each piece is stored. `$T` is the token, which `token-create` prints once on
stdout.

```sh
T=$(ssh autobahn sudo autobahn-admin token-create <handle> --agent <claude-code|codex|pi> --label <label>)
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

Codex. `codex mcp add` has no option for a static header, so the header and
the client's environment go into `config.toml` directly:

```sh
C=${CODEX_HOME:-$HOME/.codex}
mkdir -p "$C"    # codex refuses to run with a CODEX_HOME that does not exist
codex mcp add autobahn --url http://autobahn:7400/mcp
codex mcp add autobahn-client -- "$(command -v autobahn-client)" --agent codex
printf '\n[mcp_servers.autobahn.http_headers]\nAuthorization = "Bearer %s"\n' "$T" >> "$C/config.toml"
printf '\n[mcp_servers.autobahn-client.env]\nAUTOBAHN_TOKEN = "%s"\nAUTOBAHN_URL = "http://autobahn:7400"\n' "$T" >> "$C/config.toml"
mkdir -p "$C/skills"
ln -sfn /path/to/autobahn/plugins/autobahn-skills/skills/autobahn "$C/skills/autobahn"
ln -sfn /path/to/autobahn/plugins/autobahn-skills/skills/delegate "$C/skills/delegate"
```

A later `codex mcp add autobahn ...` or `codex mcp add autobahn-client ...`
replaces the entry and drops the table appended to it (`http_headers` or
`env`); append it again afterwards.

pi:

```sh
pi mcp add autobahn --url http://autobahn:7400/mcp --header "Authorization=Bearer $T"
pi mcp add autobahn-client --env AUTOBAHN_TOKEN="$T" --env AUTOBAHN_URL=http://autobahn:7400 \
  -- "$(command -v autobahn-client)" --agent pi
pi install /path/to/autobahn
```

Then `unset T`.

## Checking a connection

| Agent | Command | Expect |
|---|---|---|
| Claude Code | `claude mcp list` | `autobahn` and `autobahn-client` both `Connected` |
| pi | `pi mcp list` | `autobahn: connected, 23 tools` and `autobahn-client: connected, 7 tools` |
| Codex | `codex mcp list` | Both servers `enabled`, `autobahn` with `Bearer token` auth. This lists the config and does not connect. |

A 401 from `autobahn` means the token is wrong or revoked.

## Names

| Thing | Name |
|---|---|
| Claude Code marketplace | `autobahn` (this repository's `.claude-plugin/marketplace.json`) |
| Claude Code plugin | installed as `autobahn-skills@autobahn`; its skills use the prefix `au` |
| Skills | `autobahn` and `delegate`; in Claude Code, `au:autobahn` and `au:delegate` |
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

## Using it

The agent loads a skill when a request matches its description. It loads
`autobahn` for picking up, resuming or starting a task (references like
`WEB-12`), checkpointing, handing off, or ending a session with work in
progress. It loads `delegate` for dispatching a task to a headless worker,
a dispatched job finishing, or reviewing a worker's attempt. In Claude Code
you can also run them directly with `/au:autobahn` and `/au:delegate`.

A headless worker started by `dispatch` follows its prompt, not either
skill: the job's supervisor holds the task's lease and records the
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
| "WEB-12 is done" | `complete_task` |

A task belongs to a project, and a project to a customer. Create customers
with `sudo autobahn-admin customer-add <slug> --name <name>` and give users
access with `sudo autobahn-admin member-add <slug> <handle>` on the server
host.

Headless workers are configured per machine in
`~/.config/autobahn/client.toml`; see "Headless workers" in the README.
An optional top-level `dispatch_policy` there tells sessions how to choose a
worker. The client puts it in its MCP instructions, after the list of
dispatchable workers, in every session whose client has at least one
dispatchable worker and was started without `AUTOBAHN_WORKER` set (or with
it empty). A dispatched worker's client sees that variable only if
its agent passes it through (see the headless-worker guard in
docs/design.md). For example:

```toml
dispatch_policy = "small tasks whose acceptance criteria name a test go to pi-local; after one rejection, dispatch to claude; mutation-check pi's tests in review"
```

### Codex headless

`codex exec` (codex-cli 0.173.0), from the root of a clone and with a profile
connected by `scripts/connect-agent codex`, can pick up a task, commit on its
branch and checkpoint with release when given these overrides:

```sh
codex exec -s workspace-write -c approval_policy='"never"' \
  -c 'mcp_servers.autobahn.default_tools_approval_mode="approve"' \
  -c 'mcp_servers.autobahn-client.default_tools_approval_mode="approve"' \
  -c 'sandbox_workspace_write.network_access=true' \
  --add-dir "$PWD/.git" \
  '<prompt>'
```

In a git worktree `.git` is a file, so `--add-dir "$PWD/.git"` does not cover
the repository's git directory; `--add-dir "$(git rev-parse --git-common-dir)"`
may, but has not been tried.

| Override | Without it |
|---|---|
| `default_tools_approval_mode="approve"` | Every MCP tool call fails with `MCP tool call requires approval, but approval policy is never` (tracked as AB-69) |
| `--add-dir "$PWD/.git"` | The sandbox keeps `.git` read-only, and the agent's `git fetch` fails with `cannot open '.git/FETCH_HEAD': Operation not permitted`. Creating the task branch also writes to `.git` (not tested on its own; AB-73) |
| `network_access=true` | Not tested on its own; added so the agent's `git fetch` can reach the remote |

`autobahn-client` is not under the sandbox's network block: from a
`-s read-only` session its `checkpoint` ran `git push` and `git ls-remote`
against the remote. That commit was already pushed, so whether the client can
write to `.git` under the sandbox is untested.

In the tested run the model passed no session id to `pickup` or
`checkpoint`; it did not know its thread id, so the handoff has none. Whether
Codex exposes the id is open (AB-71).

Codex does not pass `AUTOBAHN_WORKER` to a stdio MCP server unless the
server's `env_vars` lists it, for example
`-c 'mcp_servers.autobahn-client.env_vars=["AUTOBAHN_WORKER"]'` (AB-70; see
the headless-worker guard in docs/design.md).

## Notices of failed jobs

Nothing reports a failed or timed-out job, or one whose supervisor died,
to the lead unless the lead is in `wait_job` or runs
`autobahn-client notices`. The Claude Code plugin and the pi package run
`notices` for it.

`autobahn-client notices` reads the job records under
`~/.local/state/autobahn/supervisors/` (or `--state-dir`,
`AUTOBAHN_STATE_DIR`). It needs no token or server. It prints one line per
job that:

| Reported as | When |
|---|---|
| `failed`, `timed_out`, `canceled`, `start_failed`, `terminated`, `supervisor_lost` | the job ended that way in the last 24 hours |
| `overdue` | the job is still `running` more than 2 minutes after its deadline |
| `supervisor_gone` | the record is not `done` and no process holds its `supervisor.lock` |

Each line gives the task, the job id, the worker, the state, the error and
the attempt id. The last line tells the lead to handle each job as
`au:delegate` describes: check it with `job_status`, review its attempt,
then re-dispatch the task, take it over, or release it. Nothing is printed
when there is nothing new. The command
always exits 0, and prints nothing when `AUTOBAHN_WORKER` is set, so a
dispatched worker is not told about other jobs.

Each notice is printed once per `--session <id>` (default `default`). The
notices already printed for a session are listed in
`<state_dir>/notices/<sha256 of the session id>.seen`. `--all` prints every
current notice and leaves that file alone. The command reports every job
in the state directory, not only those this session dispatched, because a
job record does not say which session dispatched it.

`--session` can also be set with `AUTOBAHN_SESSION`. `--hook claude` reads
a Claude Code hook's JSON from stdin and prints the hook's JSON reply. It
keys the seen-marker on the hook input's `session_id`, ahead of
`--session` and `AUTOBAHN_SESSION`.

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

The hooks need an `autobahn-client` released after 0.1.8 (the first with
the `notices` subcommand) on `PATH`. With an older one, or none, they exit
0 and print nothing. They read `~/.local/state/autobahn` unless
`AUTOBAHN_STATE_DIR` is set in the environment Claude Code runs in; a
state directory set only in the `autobahn-client` MCP registration is not
seen by the hooks. After updating the plugin
(`claude plugin update autobahn-skills@autobahn`), start a new session.

An idle Claude Code session, with no prompt and no turn running, gets no
notice until its next prompt or turn end. These hooks do not start a
turn.

### pi

`pi install /path/to/autobahn` installs the extension
`plugins/autobahn-skills/pi/notices.ts` with the skills. It runs
`autobahn-client notices --session <pi session id>`:

| When | What the lead gets |
|---|---|
| `before_agent_start` | the notices, as a message in the run |
| `agent_before_settle` | the notices, appended; the run continues once |
| every 60 s while the session is idle | the notices, sent with `deliverAs: "followUp"` and `triggerTurn: true`, which starts a turn |

Set `AUTOBAHN_CLIENT` to the binary's path if `autobahn-client` is not on
pi's `PATH`. Under `pi -p` the first two work. The timer does not help
there, because pi exits when the run ends.

## Tokens

On the server host:

```sh
sudo autobahn-admin token-create <handle> --agent <agent> --label <label>   # prints the token once
sudo autobahn-admin token-list [--user <handle>] [--all]
sudo autobahn-admin token-revoke --label <label>
sudo autobahn-admin token-revoke --id <id>
sudo autobahn-admin token-revoke <token>
```

`token-list` prints a header line, then one tab-separated line per active
token (with `--all`, revoked ones too): its id, user, agent (`human` for
the user's own token), label, and when it was created, last used and
revoked. `-` stands for no label and for a time that has not happened. It
never prints a token.

`token-revoke --label` refuses an empty label, and refuses when more than
one active token has the label, listing their ids. Revoke those by
`--id`. The script revokes a profile's previous token when it replaces it,
passing the token itself.
