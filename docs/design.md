# autobahn design

autobahn is a project tracker and knowledge base for a small team working
across many customer projects. People use a web UI. Agents use an MCP server.
Both call the same service layer, so an action has the same effect and the
same audit record whichever interface it came through.

## Decisions

| Decision | Choice | Reason |
|---|---|---|
| Backend | Rust, axum, sqlx | Single binary; the MCP SDK (`rmcp`) is Rust-native. |
| Storage | SQLite with FTS5 | One file to back up; full-text search without another service. Postgres if we ever need more than one server process. |
| Frontend | React + TypeScript + Vite, embedded in the binary | Milestone 2. |
| Deployment | Self-hosted, small team | Bearer tokens per actor; web login (OIDC or magic link) in milestone 2. |
| Knowledge | Markdown in the database, exported to a git repo | DB is the source of truth so access control and versioning live in one place. `autobahn-server export` writes a tree of `.md` files for backup and offline reading. |
| MCP transport | Streamable HTTP at `/mcp` | Agents on other machines connect to the same server. |

## Components

- `autobahn-server` is the shared, multi-tenant server described in this
  document. It is passive: people and agents move state forward by calling it.
- `autobahn-client` runs on each person's machine as a local stdio MCP
  server, one registration per agent, each with that agent's token. It does
  git checkpoint and pickup (see "Local client" below). It will also hold
  the person's AI subscriptions and preferences and dispatch headless
  workers; neither exists yet.
- `autobahn-types` holds the types both serialize.

## Data model

- **user**: a person. `is_admin` users see every customer.
- **actor**: who performed an action. Each user has one human actor and any
  number of agent actors (for example "claude-code on brian's laptop"). An
  agent actor has its user's access.
- **token**: a bearer token for one actor. Only the SHA-256 hash is stored.
- **customer**: the top-level access boundary. A non-admin user sees a customer
  only if they are in `customer_members`.
- **project**: belongs to one customer. Has a globally unique short `key`
  (`WEB`, `INFRA`) used in task references. May name a `repo` URL.
- **task**: `<KEY>-<n>`, numbered per project. States: `backlog`, `ready`,
  `in_progress`, `review`, `blocked`, `done`, `canceled`.
- **handoff**: the outgoing worker's markdown summary of a task, with an
  optional reference to a pushed commit (repo, branch, SHA) and the agent,
  model, session id and machine that wrote it. Append-only; the newest one is
  current. See "Handoffs" below.
- **doc**: markdown scoped to a customer or a project, addressed by a path such
  as `architecture/overview`. Every write creates a `doc_version`.
- **event**: append-only log of every mutation, with actor, scope and a JSON
  payload. Activity feeds, project briefs and task history are read from it.

All timestamps are stored as integer Unix milliseconds so comparisons in SQL
are numeric.

## Task leases

An actor claims a task before working on it. A claim sets
`lease_actor_id` and `lease_expires_at` (default 30 minutes) and moves a
`backlog`/`ready` task to `in_progress`. The claim is a single conditional
`UPDATE`; it succeeds only if there is no lease, the lease has expired, or the
caller already holds it. `log_progress` by the holder renews the lease.

A sweeper runs every 60 seconds. For each `in_progress` task whose lease has
expired, it clears the lease, sets the state back to `ready` and records a
`lease_expired` event. A crashed agent therefore leaves its task in the queue
instead of in progress indefinitely. The event's `handoff_since_claim` says
whether the holder wrote a handoff after their most recent claim (claiming
your own lease again after it expired counts as a new claim); when it is
false, the next worker starts without one and any unpushed work is only on
the previous holder's machine.

Leases apply to humans too. Once the web UI accepts writes, it will renew a
lease while the task is open and assigned to the viewer.

## Handoffs

A handoff lets a task move between people, agents from different vendors,
and machines. The outgoing worker pushes their code, then writes a handoff:
markdown with the sections Goal, Done, Decisions, Ruled out, Left to do, Open
questions and How to verify, plus `code` (repo, branch, commit) and `agent`
(agent, model, session id, machine).

- `release_task` takes an optional handoff and stores it in the same
  transaction as the release. An invalid handoff fails the whole release.
- `write_handoff` stores a checkpoint without releasing. The holder of a
  live lease can call it, and it extends their lease like `log_progress`. The
  actor who made the most recent claim can also call it after their lease
  expired, as long as nobody holds a live lease; this lets a worker that went
  quiet past its lease still save its state. It does not give the lease back.
- `release_task` refuses `done` and `canceled` tasks; reopen them with
  `update_task`.
- Bodies are limited to 64 KiB, since every claim returns the latest one.
  Agent, model, session id, machine, repo and branch strings are limited to
  256 bytes.
- `claim_task` returns the task's newest handoff alongside the task, and
  `get_task` includes it as `latest_handoff`.

Handoffs live in the server, not in the repository, so they are covered by
the customer's access control even when the code is in a public repository.
The server stores the commit reference only; it never reads the repository.

`claim_task` and `complete_task` also accept `agent`, which is recorded in the
event data. That is the raw material for comparing outcomes across agents and
models.

## Local client

`autobahn-client` couples git with the server so an agent makes one call.

`checkpoint`:

- Refuses before committing if the branch is `main` or `master`, HEAD is
  detached, a merge, cherry-pick, revert or rebase is in progress, or the
  index has unmerged paths.
- Commits the working tree. Untracked files are an error unless
  `include_untracked` is set. If the commit fails (a hook rejects it), the
  untracked files it staged are unstaged again. Changes git cannot stage
  from the top level (uncommitted work inside a submodule) are an error.
- Pushes HEAD following git's remote precedence (`branch.<b>.pushRemote`,
  `remote.pushDefault`, `branch.<b>.remote`, `origin`). When pushing to
  the upstream remote it uses the upstream's branch name, unless that is
  `main` or `master` (a branch that inherited main's upstream), in which
  case it pushes to a branch of its own name and makes that the upstream.
  It confirms with `git ls-remote` that the remote has HEAD.
- Records the handoff with `write_handoff`, or `release_task` when
  `release` is set. The repo URL is recorded with credentials removed, and
  the server rejects a URL that still contains them. If the server call
  fails after the push, the error says the commit is pushed and that the
  handoff may or may not be recorded.

`pickup`:

- Calls `claim_task`. If the latest handoff has a commit, it finds the local
  remote whose URL matches the handoff's repo (SSH and HTTPS forms of a
  hosted repository compare equal; local paths compare case-sensitively),
  fetches, checks the commit is reachable from a branch on that remote, and
  checks it out: creating the branch, fast-forwarding it, or leaving it if
  it already contains the commit.
- A dirty tree, no matching remote, a diverged local branch, or a commit not
  on the remote skips the checkout and leaves HEAD where it was; the claim
  stands and `checkout_skipped` says why.
- Branch names and commit ids from a handoff are validated before any git
  command uses them (the server validates them on write as well), so a
  handoff cannot inject git options.

Git runs with the terminal credential prompt disabled and, unless the user
configured their own ssh command, with ssh in batch mode. Every git command
has a five-minute timeout, which bounds anything else that blocks, such as a
gpg pinentry. The server connection is opened on first use and reopened once
if a call fails at the transport level. The client never handles vendor
credentials.

## Docs and concurrency

`write_doc` takes an optional `base_version`. If it is given and does not
match the current version, the write fails with a conflict and the caller
must re-read. Agents are told to always pass it.

## MCP tools

| Tool | Purpose |
|---|---|
| `whoami` | The calling actor and the customers it can see. |
| `list_projects` | Projects visible to the caller, with open task counts. |
| `project_brief` | One call for orientation: summary, open tasks, recent events, doc index. |
| `create_customer`, `create_project`, `update_project` | Setup. `create_customer` is admin-only. |
| `search_tasks` | Filter by text, project, state, `mine`. |
| `get_task` | Task detail and its event history. |
| `create_task`, `update_task` | Task edits. |
| `claim_task`, `log_progress`, `release_task`, `complete_task` | Work on a task under a lease. `claim_task` returns the latest handoff; `release_task` accepts one. |
| `write_handoff`, `list_handoffs` | Checkpoint a task you hold, and read a task's handoffs. |
| `search_knowledge`, `list_docs`, `read_doc`, `write_doc` | Knowledge base. |
| `recent_activity` | Event feed, filtered by customer or project. |

## Milestones

1. Schema, service layer, lease sweeper, MCP server, read-only JSON API, CLI
   for bootstrap (users, tokens, customers), `export`.
2. Web UI, read-only to start: board, project page, task detail, doc
   browser, activity feed, login. All writes go through MCP until a user who
   does not run agents needs to act from the UI.
3. Notifications (webhooks or Slack), task dependencies, embeddings for
   knowledge search if FTS turns out to be insufficient.
