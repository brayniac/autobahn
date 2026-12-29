---
status: shipped
opened: 2026-12-29
updated: 2026-12-29
task: AB-3948
branch: task/ab-3948
prs: []
---

# OIDC login with a server-side session cookie for the web UI

[`2026-12-09-web-ui.md`](2026-12-09-web-ui.md) shipped the read-only web UI
with no login and named OIDC as future work. AB-2529 added the one write the
UI makes — answering an owner question — authenticated by an answer token
minted with `autobahn-admin token-create HANDLE --answer` and pasted into
`/inbox/token`, which keeps a long-lived bearer token in the browser's
`localStorage`. The owner asked (2026-12-29) for the model brayniac/bark
uses instead, so no token sits in browser storage: OIDC sign-in against a
configured issuer, an allowlist mapping verified emails to human actors, and
a server-side session behind an `HttpOnly`, `SameSite=Strict`, `Secure`
cookie that holds only an opaque session id.

## What landed

- A TOML config file for `serve` (`--config`, `AUTOBAHN_CONFIG`) with
  `public_origin`, `[oidc]` (issuer, client_id, client_secret_file),
  `[session]` (ttl_hours, state_file) and `[[web.users]]`
  (`email`, `actor`). Without the flag the server behaves exactly as
  before: the sign-in routes stay unrouted (401 from the bearer fallback)
  and the token page keeps working (`crate::signin`, `main.rs`).
- `src/oidc.rs`: the authorization code flow with PKCE, ported from
  brayniac/bark `src/oidc.rs` (discovery, JWKS with refetch on an unknown
  key id, RS256-only validation, `aud`/`azp`, nonce, `email_verified`,
  bounded pending sign-ins, bounded reads, a no-redirect client). Hashing
  uses the `sha2` already in the tree instead of bark's `aws-lc-rs`;
  `jsonwebtoken` runs on its `aws_lc_rs` backend, which rustls already
  pulls in.
- `src/signin.rs`: the allowlist and the session store, ported from bark
  `src/auth.rs`: sessions keyed by the SHA-256 of the cookie value, a
  0600 state file written atomically so restarts keep sign-ins, entries
  dropped on load when expired or when `[[web.users]]` no longer maps
  their email to their actor, and a periodic sweep.
- Routes in the UI router (host-checked, outside the bearer layer),
  mounted only when configured: `GET /api/oidc/login` (302 to the
  provider, a `SameSite=Lax` state cookie scoped to `/api/oidc`),
  `GET /api/oidc/callback` (finishes the flow; an allowlisted email mapped
  to an existing human actor gets a session cookie, anyone else a refusal
  page and no cookie), `POST /api/logout` (`crate::web::login`).
- The bearer middleware (`api::authenticate`) accepts the session cookie
  wherever it accepts an answer token: the session resolves to the mapped
  human actor with `answer_only` set, so the route allowlist, the MCP tool
  allowlist and the "only a person answers an owner question" backstop
  apply unchanged, and `owner_answered` names the person. A
  cookie-authenticated non-GET request must also send an `Origin` equal to
  `public_origin` (bark's CSRF guard, defense in depth behind
  `SameSite=Strict`).
- The inbox and token pages show the signed-in state when `[oidc]` is
  configured (`InboxData.auth`, `InboxTokenData.auth`): the inbox answers
  with the session when signed in and falls back to the stored answer
  token otherwise; the token page shows "signed in as <actor>" with a
  sign-out button, or a sign-in link, and keeps the paste form only for
  deployments without OIDC.

## Decisions

- **Port bark rather than add an OIDC crate.** bark's implementation is
  small, reviewed and tested against a fake provider, and the owner asked
  for its model by name. An `openidconnect` crate dependency would be
  larger than the ported code. Reopen if a second provider's quirks (not
  Google's) need more of the spec.
- **A session is an answer token, not a new power.** The session actor
  carries `answer_only = true`, so every existing restriction and test
  covering answer tokens covers sessions; the web UI stays read-only but
  for answering questions. Widening what a signed-in person may do is a
  later task and a deliberate decision, not a side effect of this one.
- **The allowlist maps to actor handles, not actor ids.** `[[web.users]]`
  names `actor = "brian"`, the handle of the user's human actor, resolved
  with `Service::human_actor` at callback time and per request; an email
  whose handle names no user gets a clear refusal, so a config typo cannot
  mint a session for nobody.
- **The server does not terminate TLS.** `Secure` cookies need HTTPS at
  `public_origin`; the deployment's front end provides it, and the README
  documents the requirement. The `cookie_secure` key (default true) exists
  only to try the flow over plain HTTP on localhost, as in bark.

## Ruled out

- Keeping the answer token as the browser credential and only hiding the
  paste page: the owner's request is that no long-lived bearer token sits
  in browser storage. Reopen: never; this entry replaces that model where
  OIDC is configured, and keeps it where it is not.
- A cookie accepted by every `/api` route (per-user visibility in the UI):
  out of scope; the UI still reads as the fixed admin viewer. Reopen when
  per-user visibility is designed (named as future work in
  [`2026-12-09-web-ui.md`](2026-12-09-web-ui.md)).
- Sessions in SQLite instead of a state file: bark's file model is proven,
  keeps session secrets (hashed) out of the database and its backups, and
  needs no migration. Reopen if session counts outgrow one file (the store
  caps at 1024 live sessions).

## Verification

- `cargo test --locked --workspace`
- `.autobahn/pre-handoff`
