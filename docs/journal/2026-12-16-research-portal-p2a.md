---
status: shipped
opened: 2026-12-16
updated: 2026-12-16
task: AB-1230
branch: task/ab-1230
prs: []
commits: [975757c]
---

# Research portal P2a: `autobahn-server` `--researcher-url`, `ResearchClient`, batch task join, nav tab, `/research` and `/research/day` Svelte pages

Related:
- [docs/research-portal.md](../../docs/research-portal.md) (Sections 1.2, 2.1, 3.1–3.4, 4.1–4.3, 6 item 2)
- [Research portal in the autobahn web UI: design](2026-12-16-research-portal-design.md)
- [Research portal P1: `researcher serve` JSON API v1 and `tiny_http` hardening](2026-12-16-research-portal-api-v1.md)

## Goal

Implement Step P2a of the unified research portal (`docs/research-portal.md`
Section 6 item 2): add `--researcher-url` / `AUTOBAHN_RESEARCHER_URL` with
startup URL/SSRF validation in `autobahn-server`, build `ResearchClient` and
split HTML/JSON `ResearchError` mapping, extend `Hidden::load` with full
`project_key_aliases` rename and merge expansion, add batched alias-aware
`Service::task_states_by_refs`, integrate the conditional `Research` nav tab
via `#autobahn-ui` and Askama `base.html`, build `/research`, `/research.json`,
`/research/day/{date}`, and `/research/day.json/{date}` in Svelte while keeping
`CSP` (`form-action 'none'`) unchanged, and add router, vitest, and cross-crate
contract tests.

## What landed

- **Dependencies & CLI** (`crates/autobahn-server/Cargo.toml`,
  `crates/autobahn-server/src/main.rs`, `crates/autobahn-server/src/api.rs`):
  - Moved `reqwest` from `[dev-dependencies]` to `[dependencies]` with
    `default-features = false, features = ["json", "query", "rustls"]`
    (no `Cargo.lock` change needed; `--locked` passes) and added
    `ca-certificates` to `[package.metadata.deb] depends`.
  - Added `--researcher-url <URL>` / `AUTOBAHN_RESEARCHER_URL` to `Cmd::Serve`
    and `api::Config::researcher_url: Option<String>` with startup validation
    (`validate_researcher_url` in `web/research_client.rs`): requires `http` or
    `https`, host, empty or `/` path (normalized without trailing `/`), no
    userinfo/query/fragment, rejects `169.254.0.0/16`, `fe80::/10`,
    `fd00:ec2::254`, IPv4-mapped/compatible IPv6 equivalents, `0.0.0.0`, and
    `::`, and logs a startup warning on non-loopback `http`.
- **Upstream client & error mapping**
  (`crates/autobahn-server/src/web/research_client.rs`,
  `crates/autobahn-server/src/web/research.rs`):
  - `ResearchClient` built with `reqwest::redirect::Policy::none()`, 2 s
    connect timeout, 10 s (`/api/v1/overview`, `/api/v1/papers`) and 5 s
    (`/api/v1/day/{date}`, `/api/v1/health`) timeouts, 16 MiB `Content-Length`
    and streaming response body cap, and typed URL/query construction (no raw
    passthrough). Local `#[serde(default)]` wire structs with no
    `deny_unknown_fields` and open string vocabularies as `String`.
  - `ResearchError` with `ResearchHtmlError` (Askama `ErrorPage` carrying
    `research_enabled: true`) and `ResearchJsonError` (`application/json`
    `{"error": "..."}`) across `400`/`404` (`code: "not_found"`)/`501`
    (`code: "unknown_route"` or pre-P1 non-JSON `404`)/`502`/`503`/`504`.
- **Alias expansion & batched live task join**
  (`crates/autobahn-server/src/service/merge.rs`,
  `crates/autobahn-server/src/service/tasks.rs`,
  `crates/autobahn-server/src/web/mod.rs`):
  - Replaced `keys_merged_into` in `Hidden::load` with
    `Service::hidden_project_keys_and_aliases` (recursive CTE collecting all
    current keys and `project_key_aliases` rename `merged = 0` and merge
    `merged = 1` rows across hidden projects and any projects merged into them).
    `/research*` passes that sorted key set as `exclude_projects=...`, rejects
    `?project=<hidden>` (case-insensitively, including aliases) with the
    identical `400` status and message format as `researcher`'s
    `UnknownProject`, and post-filters rows after `task_ref` resolution.
  - Added `Service::task_states_by_refs` resolving up to 200 refs per chunk in
    at most 2 SQLite queries (`task_ref_aliases` first, then `projects` +
    `project_key_aliases WHERE merged = 0`, followed by one combined `events`
    + `task_labels` query over `json_each`), deriving `LiveTaskTriage`
    (`proposed`, `accepted`, `declined`, `open`, `closed` — including legacy
    both-labels -> `closed` and accepted-then-canceled -> `accepted` with live
    `state: canceled`).
- **Nav bar & Svelte pages** (`crates/autobahn-server/src/web/app.rs`,
  `crates/autobahn-server/templates/web/base.html`, `web/`):
  - `app::shell` accepts `research_enabled: bool` and emits
    `<script type="application/json" id="autobahn-ui">{"research":true}</script>`
    when enabled; `web/src/lib/data.ts` exports `uiConfig()`; `Layout.svelte`
    and `templates/web/base.html` conditionally render `Research` (threaded
    through `TaskPage`, `ErrorPage`, `WebError`, `ResearchHtmlError`).
  - `/research*` routes are unmounted when `--researcher-url` is unset.
  - Generalized `web/src/lib/heatmap.ts` (`grid<T extends { day: string }>` +
    `busiestDay`), added `Research.svelte`, `ResearchDay.svelte`,
    `ResearchNav.svelte`, `ResearchTaskCell.svelte`, `web/src/lib/research.ts`,
    `web/research.html`, `web/research-day.html`, `ts-rs` bindings in
    `web/src/lib/types/api.ts`, and rebuilt `crates/autobahn-server/web-dist/`.
    Filter form uses `onsubmit` + `preventDefault()` + `window.location.assign`,
    keeping `CSP` (`form-action 'none'`) unchanged.
- **Tests**:
  - `crates/autobahn-server/tests/research_portal.rs`: service tests for
    `task_states_by_refs` and router tests covering mounted vs unmounted, Host
    `403`, method `405`, CSP unchanged, rename/merge alias exclusion +
    existence-probing parity + defense-in-depth post-filtering, and
    `400`/`404`/`501`/`502`/`503`/`504` on both HTML and `.json`.
  - `web/test/research.test.ts`, `web/test/data.test.ts`, `web/test/dist.test.ts`.
  - `crates/researcher/tests/portal_contract.rs`: cross-crate contract test
    against an in-process `researcher::stream::Server` plus missing-optional-field
    and unknown-extra-field/novel-vocabulary fixture tests.

## Decisions (and why)

- **Parse `/research` and `/research/day/{date}` query strings via `RawQuery`**:
  Axum's default `Query<T>` extractor returns plain-text `400` rejections, which
  would break split HTML (`ErrorPage`) vs `.json` (`{"error": "..."}`) error
  handling and could allow unknown parameters (or caller-supplied
  `exclude_projects`). A dedicated typed parser routes every validation error
  through `ResearchError`.
- **Combine `events` and `task_labels` in one query in `task_states_by_refs`**:
  Using scalar subqueries against `events_task (task_id, id)` and
  `task_labels (task_id, label)` over `json_each(?1)` guarantees at most 2
  SQLite queries per 200-ref chunk without hitting SQLite bind parameter limits.
- **Sub-navigation shows only `Overview` in P2a**: avoids dead links to
  unmounted P2b (`/research/papers`) and AB-577b (`/research/digest`,
  `/research/feedback`) routes while establishing `ResearchNav.svelte` as the
  single place later phases add links.

## Ruled out

- **Sharing `/api/v1/*` structs in `autobahn-types`**: ruled out per
  `docs/research-portal.md` Section 2.1; local `#[serde(default)]` wire structs
  plus `crates/researcher/tests/portal_contract.rs` enforce mixed-version
  compatibility. Reopen if a third consumer needs the same wire structs.
- **Relaxing `form-action 'none'` in `web::CSP`**: ruled out per Section 3.4;
  `Research.svelte` handles `<form onsubmit>` with `preventDefault()` and
  `window.location.assign(...)`.

## Verification

- Gates:
  - `cargo fmt --all -- --check`: pass
  - `cargo clippy --locked --workspace --all-targets -- -D warnings`: pass
  - `cargo test --locked -p autobahn-server`: pass
  - `cargo test --locked -p researcher`: pass
  - `./scripts/ci-web.sh`: pass
- Mutation checks (11 mutations applied individually and seen red before
  restoration):
  - Disabling IPv4-mapped/compatible IPv6 check in `is_forbidden_ipv6` failed
    `url_validation_rejects_bad_schemes_parts_and_ssrf_targets`.
  - Switching `redirect::Policy::none()` to `default()` failed
    `error_mapping_splits_html_and_json_across_all_status_codes`.
  - Disabling the streaming body cap check failed
    `error_mapping_splits_html_and_json_across_all_status_codes`.
  - Collapsing `404` `unknown_route` into `NotFound` failed
    `error_mapping_splits_html_and_json_across_all_status_codes`.
  - Dropping `project_key_aliases` from `hidden_project_keys_and_aliases` failed
    `exclude_projects_expands_rename_and_merge_aliases_probing_parity_and_post_filtering`.
  - Disabling defense-in-depth post-filtering on resolved canonical `task_ref`
    project failed
    `exclude_projects_expands_rename_and_merge_aliases_probing_parity_and_post_filtering`.
  - Disabling `?project=<hidden>` pre-check failed
    `exclude_projects_expands_rename_and_merge_aliases_probing_parity_and_post_filtering`.
  - Removing `&& !has_not_relevant` in `derive_live_triage` (legacy both-labels)
    failed `task_states_by_refs_resolves_aliases_triage_cases_and_chunks`.
  - Gating `Some("accepted")` on `!closed` in `derive_live_triage`
    (accepted-then-canceled) failed
    `task_states_by_refs_resolves_aliases_triage_cases_and_chunks`.
  - Adding `#[serde(deny_unknown_fields)]` to `OverviewWire` failed
    `wire_deserializers_accept_newer_payloads_with_extra_fields_and_novel_vocab`.
  - Removing `event.preventDefault()` in `Research.svelte` failed
    `web/test/research.test.ts`.

## Left to do

Unblocks the next steps in `docs/research-portal.md` Section 6:
- `P2b`: `/research/papers` and `/research/papers.json` Svelte page.
- `AB-576`: `runs` table, `/api/v1/runs`, and Runs/Mirror section in
  `Research.svelte`.
- `AB-577a` / `AB-577b`: `/api/v1/papers/{*id}`, `/api/v1/digest`,
  `/api/v1/feedback` and corresponding Svelte views.
- Operational follow-up: configure `AUTOBAHN_RESEARCHER_URL` in
  `/etc/autobahn/server.env` and update READMEs.
