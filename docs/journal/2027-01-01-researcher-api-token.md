---
status: shipped
opened: 2027-01-01
updated: 2027-01-01
task: AB-6235
branch: task/ab-6235
prs: []
---

# A bearer token on the researcher API

Shipped in researcher 0.9.12 and autobahn-server: `researcher serve` can
require a bearer token on its JSON API, and autobahn-server sends one. It
answers the question that
[the paper search and text entry](2026-12-31-researcher-paper-search-and-text.md)
(AB-5854) and
[the paper corpus tools entry](2027-01-01-paper-corpus-mcp-tools.md)
(AB-5856) left open.

## Goal

`GET /api/v1/papers/<id>/text` writes to the mirror and fetches from arXiv's
bucket. Before this change the API had no authentication: a firewall limits
its port to one host and the VM, but any process on that host could call it.
The owner decided on 2027-01-01, in an attended session, to issue a token.

## What shipped

- researcher: `serve --token-file <path>` (env `RESEARCHER_API_TOKEN_FILE`)
  reads the token once at start with `instance::read_token`, the reader of
  the judge and autobahn token files (`crates/researcher/src/main.rs`).
  `stream::Server::start_with_token` passes it to `respond`, which answers
  every `/api/v1` path but `/api/v1/health` with `401 unauthorized` (and
  `WWW-Authenticate: Bearer`) unless the request carries
  `Authorization: Bearer <token>` (`crates/researcher/src/stream.rs`,
  `bearer_matches`; `api::unauthorized` in `crates/researcher/src/api.rs`).
  Without the flag nothing changes.
- autobahn-server: `serve --researcher-token-file <path>` (env
  `AUTOBAHN_RESEARCHER_TOKEN_FILE`) is read with
  `signin::read_client_secret` into `api::Config::researcher_token`
  (`crates/autobahn-server/src/main.rs`, `researcher_token`).
  `ResearchClient::with_token` sends it on every request, for the MCP tools
  and the `/research` pages (`crates/autobahn-server/src/web/research_client.rs`).
  A researcher `401` is `researcher_unauthorized: ...` from `search_papers`
  and `get_paper` (`crates/autobahn-server/src/papers.rs`, `corpus_error`)
  and a 502 "refused this server's credentials" on the `/research` pages.
- The unit comment in `crates/researcher/debian/researcher-serve.service`,
  `docs/research-portal.md` and `docs/design.md` ("Paper corpus tools").

## Decisions

- **Health stays tokenless.** The task allowed it; the firewall covers it,
  and it says nothing a caller could use against the text route. The
  `/stream` route and the HTML pages are not covered either: the task scoped
  the token to `/api/v1`, and a browser on the LAN reads the pages.
- **The token is checked before the method and the route.** A `POST` or an
  unknown `/api/v1` path without the token gets `401`, not `405` or `404`,
  so a caller without it learns nothing about the routes.
- **The comparison is constant-time**, by hand, rather than a new
  dependency. It walks every byte the caller sent whatever the token's
  length, so its time does not reveal that length either (a review note on
  the first attempt).
- **`Bearer` is matched in any case**, as RFC 7235 says auth schemes are.
- **The server reads its file as it reads the OIDC client secret**: mode
  0600, one value, the value never in an error. `--researcher-token-file`
  without `--researcher-url` is refused at start, since it would be unused.
- **The slot is beside `--researcher-url`** as a file path, as the AB-5856
  entry recorded, not a `serve --config` block.
- **researcher goes to 0.9.12**: 0.9.11 was unreleased when this work
  began, but the Version 0.1.38 release (6e0d77d1) published it first. The
  tag builds researcher's package only for a version not yet published
  (`.rack-ci.toml`), so without the bump the token check would never ship.

## Ruled out

- A `[serve] token_file` key in the instance's `config.toml`. The unit reads
  its host settings from `/etc/researcher/serve.env`, where the deployment
  puts the path; a flag with an env default covers that. Reopen if an
  instance needs the setting without an environment file.
- Covering `/stream` and the HTML pages. Another researcher pulls `/stream`
  with no token support, and the pages are read in a browser. Reopen if the
  firewall is widened past the one host.

## Verification

- `cargo test --locked -p researcher --test api token`: 2 passed
  (`with_a_token_every_api_route_but_health_needs_the_bearer`,
  `without_a_token_the_api_stays_open`).
- `cargo test --locked -p autobahn-server --test papers`: 6 passed, among
  them `the_researcher_token_is_sent_and_a_refusal_is_named`, which checks
  that the token is sent and that no token value is in a tool result or
  error.
- `cargo test --locked -p researcher` (21 test binaries) and
  `cargo test --locked -p autobahn-server` (45) passed with no failure;
  `cargo clippy --locked --workspace --all-targets -- -D warnings` is clean.
  The new `api::Config` field is also set in the autobahn-client and
  researcher test servers that build one.

## Left to do

- Deploy, after the release: mint the token file on the VM (readable by the
  `researcher` user the unit runs as, mode 0600), put
  `RESEARCHER_API_TOKEN_FILE=<path>` in `/etc/researcher/serve.env`, put the
  same value in a mode 0600 file on the autobahn-server host and pass it as
  `--researcher-token-file` (or `AUTOBAHN_RESEARCHER_TOKEN_FILE`), then
  restart both. Start the server first with the token set, then the
  researcher: a server with a token works with a researcher that requires
  none.
