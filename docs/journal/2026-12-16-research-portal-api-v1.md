---
status: shipped
opened: 2026-12-16
updated: 2026-12-16
task: AB-1229
branch: task/ab-1229
prs: []
commits: [7d0f989]
---

# Research portal P1: `researcher serve` JSON API v1 and `tiny_http` hardening

Related:
- [docs/research-portal.md](../../docs/research-portal.md) (Sections 1.1, 2.1–2.4, 5, 6 item 1)
- [Research portal in the autobahn web UI: design](2026-12-16-research-portal-design.md)
- [Papers list and search page in `researcher serve`](2026-12-15-researcher-papers-page.md)

## Goal

Implement Step P1 of the unified research portal (`docs/research-portal.md`
Section 6 item 1): extract shared structured data builders from
`crates/researcher/src/portal.rs` and `crates/researcher/src/papers.rs`, expose
the read-only JSON API v1 (`/api/v1/health`, `/api/v1/overview`,
`/api/v1/day/{date}`, `/api/v1/papers`) in `crates/researcher/src/api.rs` routed
through `stream::respond`, and harden `stream::Server` against slow-query thread
starvation, runaway SQLite scans, and post-panic connection poisoning.

## What landed

- **Shared structured data builders** (`crates/researcher/src/portal.rs`,
  `crates/researcher/src/papers.rs`):
  - Single-pass profile loader (`portal::load_profiles`) reading each
    `profiles/*.toml` once to collect `(Prompt, title, project: Option<String>)`
    instead of parsing every profile file twice per request.
  - `portal::overview_data` and `portal::day_data` build structured overview and
    per-day datasets (totals, window days, harvest state, activity, filtered/sorted/paged
    flags, and batched latest-feedback lookup preferring non-`none` answers over
    `none` with `answered_at DESC, rowid DESC` tie-breaking). Standalone HTML
    `/`, `/days`, and `/day/<date>` now format directly from these builders.
  - `papers::papers_data` builds structured paper pages with configurable
    `page_size`, `include_categories`, `exclude_projects`, and a batched
    `IN (paper_ids)` lookup against `posted` for flagged verdicts' `task_ref`.
    Standalone HTML `/papers` formats directly from `papers_data`.
  - Nullable `"project": string | null` across every profile, flag, group, and
    verdict object when `autobahn = None` (HTML continues displaying the profile
    name in its project column without changing the wire contract).
  - `exclude_projects` (case-insensitive, trimmed, comma-separated) filters out
    matching profiles in `portal::context` before totals, daily counts,
    `expected_pairs`, `judged_pairs`, activity (`recent_judged`,
    `latest_judged_at`, `remaining_pairs_in_window`), filter validation,
    pagination, verdicts, `none_profiles`, and `unjudged_profiles`. Unmapped
    profiles (`autobahn = None`) and raw arXiv paper counts stay visible.
- **Read-only JSON API v1** (`crates/researcher/src/api.rs`, routed in
  `crates/researcher/src/stream.rs`):
  - `GET /api/v1/health` (always `200 OK`, reporting `api_version: 1`, `service`,
    `version`, `schema_version`, `model`, `profiles_count`, `profiles_error`,
    `posting_enabled`, `post_from`, `capabilities: ["overview", "day", "papers"]`).
  - `GET /api/v1/overview`, `GET /api/v1/day/{date}`, `GET /api/v1/papers`.
  - Standard error envelope (`{ "api_version": 1, "error": { "code", "message" } }`)
    with distinct `not_found` (missing resource) vs `unknown_route` (unrecognized
    `/api/v1/*` path), `bad_request`, `no_model`, `method_not_allowed`,
    `timeout`, `busy` (with `Retry-After: 1`), and `internal`.
- **`tiny_http` and SQLite hardening** (`crates/researcher/Cargo.toml`,
  `crates/researcher/src/stream.rs`):
  - Enabled `rusqlite` `features = ["bundled", "hooks"]` (no `Cargo.lock`
    changes required; `--locked` passes).
  - Raised `SERVE_THREADS` from `4` to `8` and gated heavy portal/API queries
    behind a 4-slot atomic counter (`MAX_HEAVY_QUERIES = 4`, returning
    `503 busy` with `Retry-After: 1` when saturated, keeping 4 threads free for
    `/stream` and `/api/v1/health`).
  - Changed `stream::respond` to `&mut Db`, installing per-request SQLite
    `progress_handler` deadlines (`9 s` for overview/papers, `4.5 s` for day;
    none on `/stream` or `/api/v1/health`; `OperationInterrupted` -> `504 timeout`)
    and `5 s` API `busy_timeout` (`DatabaseBusy`/`DatabaseLocked` -> `503 busy`
    with `Retry-After: 1`). Unconditionally clears `progress_handler(0, None)`
    and restores `busy_timeout(30 s)` after `catch_unwind` returns.

## Decisions (and why)

- **Scope `activity` by inclusion of visible profiles when `exclude_projects` is
  non-empty**: using `WHERE profile IN (<visible>)` prevents both currently
  excluded profiles and historical rows of removed/renamed hidden profiles from
  leaking into `recent_judged` or `latest_judged_at`, while leaving unscoped
  `activity` unchanged when `exclude_projects` is empty.
- **Keep `include_categories=false` consistent with `category=` resolution**:
  when `category` is passed with `include_categories=false`, `papers_data` still
  runs the recursive index seek to resolve canonical category casing and
  `category_matched`, returning `categories: []`; when `category` is omitted and
  `include_categories=false`, the category query is skipped entirely.
- **Apply the same 4-slot cap and query deadlines to standalone HTML routes**:
  protects `/stream` and `/api/v1/health` from heavy browser traffic as well as
  API traffic without changing normal HTML behaviour.

## Ruled out

- **Separate SQLite query implementations for HTML vs JSON**: ruled out per
  `docs/research-portal.md` Section 5; both paths call `portal::overview_data`,
  `portal::day_data`, and `papers::papers_data`. Reopen only if standalone HTML
  is removed.
- **Migrating `researcher serve` to `axum` in P1**: ruled out per
  `docs/research-portal.md` Section 2.4; reopen for `AB-565` (write API).

## Verification

- Gates:
  - `cargo fmt --all -- --check`: pass
  - `cargo clippy --locked --workspace --all-targets -- -D warnings`: pass
  - `cargo test --locked -p researcher`: pass (all unit and integration tests,
    including `tests/api.rs` and `stream::tests`)
  - `bash crates/researcher/tests/scripts.sh`: pass
- Mutation checks (11 mutations applied individually against backed-up files and
  seen red with `exit=101`, then restored):
  - Skipping `reset_db_limits` after `catch_unwind` failed
    `a_panicking_request_leaves_the_workers_answering`.
  - Disabling `progress_handler` failed
    `progress_handler_interrupts_api_and_portal_with_504_while_stream_and_health_succeed`.
  - Raising `MAX_HEAVY_QUERIES` to `8` and bypassing `HeavySlots::try_acquire`
    both failed `heavy_query_cap_returns_503_busy_while_stream_and_health_stay_responsive`.
  - Dropping `Retry-After` in `send_json` failed the `Retry-After: 1` assertion.
  - Disabling `exclude_projects` filtering and disabling `activity` profile
    scoping both failed `overview_exclude_projects_scopes_profiles_totals_days_activity_flags_and_project_filter`.
  - Substituting `profile` for `None` `project` and dropping `answer <> 'none'`
    feedback priority both failed `overview_returns_full_contract_every_query_param_and_feedback_priority`.
  - Skipping batched `posted_task_refs` failed
    `papers_endpoint_supports_every_filter_task_ref_batch_and_exclude_projects`.
  - Returning `not_found` instead of `unknown_route` failed
    `error_responses_and_standalone_non_regression`.

## Left to do

Unblocks the next steps in `docs/research-portal.md` Section 6:
- `P2a`: `autobahn-server` `--researcher-url`, `ResearchClient`, batch task join,
  `Research` nav tab, `/research` and `/research/day/{date}` Svelte pages +
  cross-crate contract tests.
- `P2b`: `autobahn-server` `/research/papers` Svelte page.
- `AB-576`: `runs` table and `/api/v1/runs`.
- `AB-577a` / `AB-577b`: `/api/v1/papers/{*id}`, `/api/v1/digest`,
  `/api/v1/feedback` and corresponding Svelte views.
