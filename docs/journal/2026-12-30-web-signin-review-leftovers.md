---
status: shipped
opened: 2026-12-30
updated: 2026-12-30
task: AB-4136
branch: task/ab-4136
prs: []
---

# Two leftovers of the web sign-in review

Follow-up of [`2026-12-29-web-oidc-login.md`](2026-12-29-web-oidc-login.md)
(AB-3948). Its security review accepted the change with two remarks, both in
`crates/autobahn-server/src`.

## What landed

- `check_discovery` in `src/oidc.rs` read the issuer's scheme with
  `issuer.starts_with("https://")`. The config check in `src/signin.rs`
  parses the issuer, so `issuer = "HTTPS://idp.example.test"` passed it, and
  then the check that the token endpoint and JWKS are https was skipped for a
  provider whose discovery names itself the same way. The check now parses
  each URL and compares `Url::scheme()`, which is lowercase: the endpoints
  must be https unless the issuer's parsed scheme is `http` (the config check
  allows http only for a loopback host). Test:
  `oidc::tests::uppercase_https_issuer_needs_https_endpoints`.
- `tests/web_login.rs`
  `with_secure_cookies_only_the_prefixed_cookie_counts`: with
  `cookie_secure` on (the default), a valid session id sent as
  `autobahn_session` gets 401 from `/api/me`, and as
  `__Host-autobahn_session` gets 200. The code
  (`WebAuth::session_id` in `src/signin.rs`) was already right; no test
  failed when it also accepted the unprefixed name.

## Decisions

- Compare the parsed scheme rather than refuse an issuer that is not in its
  serialized form. Refusing would also work, but the ID token's `iss` is
  compared as a string with the configured issuer, so a provider that spells
  itself `HTTPS://` would need that spelling in the config; parsing keeps
  that working and closes the gap in the one place it mattered. Endpoints are
  parsed too, so an `HTTPS://` endpoint is accepted (reqwest connects to it
  over TLS) and one that does not parse is refused.

## Verification

- `cargo test --locked -p autobahn-server --lib --test web_login` at 471735a:
  131 and 18 passed.
- With the old `issuer.starts_with("https://")` put back,
  `uppercase_https_issuer_needs_https_endpoints` failed.
- With `session_id` also accepting `autobahn_session`
  (`.or_else(|| cookie_from_header(h, COOKIE_INSECURE))`),
  `with_secure_cookies_only_the_prefixed_cookie_counts` failed: 200, not 401.

## Left to do

Nothing.
