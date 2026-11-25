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
- `autobahn-client` runs on each person's machine as a local MCP server. It
  knows that person's AI subscriptions and preferences, does git checkpoint
  and pickup, and dispatches headless workers. It is not yet implemented.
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
  (`WEB`, `INFRA`) used in task references.
- **task**: `<KEY>-<n>`, numbered per project. States: `backlog`, `ready`,
  `in_progress`, `review`, `blocked`, `done`, `canceled`.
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
instead of in progress indefinitely.

Leases apply to humans too. Once the web UI accepts writes, it will renew a
lease while the task is open and assigned to the viewer.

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
| `claim_task`, `log_progress`, `release_task`, `complete_task` | Work on a task under a lease. |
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
