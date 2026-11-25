# autobahn

A project tracker and knowledge base for a team of people and agents. Agents
work through an MCP server; people will use a web UI (milestone 2). Both go
through the same service layer and every change is recorded in an event log.

See [docs/design.md](docs/design.md) for the data model, task leases,
handoffs and the MCP tool list.

## Layout

| Crate | Role |
|---|---|
| `crates/autobahn-server` | Shared team server: MCP, JSON API, storage, lease sweeper. Binary `autobahn-server`. |
| `crates/autobahn-client` | Local stdio MCP for one agent on one machine: git checkpoint and pickup coupled with the server. Binary `autobahn-client`. Subscriptions and dispatch are planned. |
| `crates/autobahn-types` | Types both sides serialize. |

## Quickstart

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

When serving on a hostname other than localhost, pass it with
`--allowed-host autobahn.example.internal`; `/mcp` rejects requests whose
`Host` header is not on the list.

## Commands

| Command | Purpose |
|---|---|
| `serve` | HTTP server: MCP at `/mcp`, read-only JSON API at `/api`, `/healthz`. Also runs the lease sweeper. |
| `user-add`, `token-create`, `token-revoke` | Users and bearer tokens. |
| `customer-add`, `member-add` | Customers and who can see them. Non-admin users see only customers they are members of. |
| `export DIR [--commit]` | Write every doc's current version to `DIR` as markdown and optionally commit it. |

## JSON API

All routes need `Authorization: Bearer <token>`.

| Route | Returns |
|---|---|
| `GET /api/me` | Caller and visible customers |
| `GET /api/projects?customer=&include_inactive=` | Projects |
| `GET /api/projects/{KEY}` | Project brief |
| `GET /api/tasks?query=&project=&customer=&states=a,b&all=&mine=&limit=` | Tasks |
| `GET /api/tasks/{KEY-N}` | Task, latest handoff and history |
| `GET /api/tasks/{KEY-N}/handoffs?limit=` | Handoffs, newest first |
| `GET /api/docs?customer=&project=` | Doc index |
| `GET /api/docs/read?project=&customer=&path=&version=` | One doc |
| `GET /api/search?q=&customer=&project=` | Doc search hits |
| `GET /api/activity?customer=&project=&limit=` | Events, newest first |

## Development

```sh
cargo test
cargo clippy --all-targets
```
