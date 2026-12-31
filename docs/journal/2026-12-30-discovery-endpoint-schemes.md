---
status: shipped
opened: 2026-12-30
updated: 2026-12-30
task: AB-4566
branch: task/ab-4566
prs: []
---

# Discovery endpoint schemes: authorization endpoint and loopback issuers

Follow-up of
[`2026-12-30-web-signin-review-leftovers.md`](2026-12-30-web-signin-review-leftovers.md)
(AB-4136, PR #330), whose review found two older gaps in `check_discovery`
in `crates/autobahn-server/src/oidc.rs`. Both matter only for a provider
whose discovery document is wrong or hostile.

## What landed

- `authorization_endpoint` was only parsed (in `Provider::start`), never
  checked for https. An https issuer whose discovery named an http one sent
  the browser there with `state`, `nonce` and the PKCE challenge in clear.
  It is now checked with `token_endpoint` and `jwks_uri`. Test:
  `oidc::tests::https_issuer_needs_https_authorization_endpoint`.
- For an http issuer (which the config check in `src/signin.rs` allows only
  on a loopback host) no endpoint was checked, so its discovery could name
  an http token endpoint on another host, and the client secret went there
  in clear. Each endpoint of an http issuer must now be https, or http on a
  loopback host. Test:
  `oidc::tests::loopback_issuer_endpoints_are_https_or_loopback_http`, for
  each of the three endpoints.

## Decisions

- Reuse the config check's loopback rule: `signin::is_loopback` is now
  `pub(crate)` and `check_discovery` calls it, so the two cannot drift.
- An https issuer may not use http even on a loopback host. The task asked
  for the https rule unchanged for https issuers, and no real https provider
  needs it. Reopen if a test setup needs an https issuer with loopback http
  endpoints.

## Verification

- `cargo test --locked -p autobahn-server --lib --test web_login` at
  a375a3d: 133 and 18 passed.
- With `authorization_endpoint` taken out of the checked list, both new tests
  failed.
- With any http endpoint accepted for an http issuer (the loopback host test
  dropped), `loopback_issuer_endpoints_are_https_or_loopback_http` failed.

## Left to do

Nothing.
