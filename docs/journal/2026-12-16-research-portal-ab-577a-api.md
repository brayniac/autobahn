---
status: shipped
opened: 2026-12-16
updated: 2026-12-16
task: AB-1231
branch: task/ab-1231
prs: []
commits: []
---

# Research portal AB-577a: `researcher serve` paper detail, digest, and feedback JSON endpoints

Related:
- [docs/research-portal.md](../../docs/research-portal.md) (Sections 2.1–2.4, 5, 6 item 5)
- [Research portal in the autobahn web UI: design](2026-12-16-research-portal-design.md)
- [Research portal P1: `researcher serve` JSON API v1 and `tiny_http` hardening](2026-12-16-research-portal-api-v1.md)

## Goal

Implement Step `AB-577a` of the unified research portal (`docs/research-portal.md`
Section 6 item 5) in `crates/researcher`: expose `GET /api/v1/papers/{*id}`,
`GET /api/v1/digest`, and `GET /api/v1/feedback`, advertise `paper_detail`,
`digest`, and `feedback` in `/api/v1/health` `capabilities`, scope historical
table queries to currently loaded visible profiles, and enforce `4.5 s` SQLite
`progress_handler` deadlines and the 4-slot heavy-query cap on all three
endpoints without adding standalone HTML pages or an unauthenticated web
feedback form.

## What landed

- **Unversioned arXiv ID validator (`crates/researcher/src/profile.rs`)**:
  - Extracted `profile::is_unversioned_arxiv_id` from `profile::is_arxiv_id` so
    new-style (`YYMM.NNNN[N]`) and old-style (`<archive>[.<SUB>]/YYMMNNN`, e.g.
    `cs/0701001`, `cs.DC/0701001`) unversioned IDs are validated identically
    while rejecting `vN` version suffixes, path traversal (`..`), percent
    escapes, trailing/leading slashes, whitespace, and control characters.
- **Extended `digest::pending` (`crates/researcher/src/digest.rs`)**:
  - Added `mechanism: Option<String>` and `prompt: String` to `digest::Flag` and
    `digest::pending_for_profiles` so `match digest` and `GET /api/v1/digest?mode=pending`
    share one SQL query while letting the HTTP endpoint scope pending flags in
    SQL to visible target profiles.
- **Shared profile/feedback helpers (`crates/researcher/src/portal.rs`)**:
  - Extracted `portal::visible_profiles` (loading and `exclude_projects`-filtering
    profiles without requiring a judge model) and exposed `portal::latest_feedback`
    to `crate::api`.
- **Three JSON API v1 endpoints (`crates/researcher/src/api.rs`)**:
  - `GET /api/v1/papers/{*id}`: validates unversioned arXiv IDs (supporting `/`
    in old-style IDs; `400 bad_request` on invalid syntax, `404 not_found` when
    absent from `papers`, distinct from `unknown_route`), returns full paper
    metadata (`deleted` boolean, primary-first `categories`), mirror `versions`
    and latest `text_status`, current-prompt (`model == ctx.model` and current
    prompt hash) followed by historical `verdicts`, `posted` rows, and all
    `feedback` rows omitting `feedback.client`.
  - `GET /api/v1/digest`: supports `date=YYYY-MM-DD` (defaulting to newest
    visible digest date), `mode=pending` (returning `date: null` and
    `digest_date: null`, with `mechanism` and `current_prompt`), `project`, and
    `exclude_projects`; returns up to 90 newest distinct `available_dates`
    scoped to visible profiles; orders items confirmed (`relevant`) first, then
    unanswered (no feedback or `none`), then rejected (`not-relevant`) last,
    strong before weak, newest submitted first.
  - `GET /api/v1/feedback`: supports `since`, `until`, `project`,
    `reasons_limit` (`1..=200`, default `50`), and `exclude_projects`; works
    even when no judge model is configured (`model: null`); computes per-profile
    and micro-averaged aggregate counts (`posted_flags`, `answered_*`,
    `awaiting_feedback`, `strong_*`, `weak_*`, `strong_precision`,
    `weak_precision`, `overall_precision` excluding `none` with `null` on zero
    denominator, `recall_samples_*`) plus per-profile `not_relevant_reasons`
    with uncapped `total` and `reasons_limit`-capped `items`.
  - Advertises `["overview", "day", "papers", "paper_detail", "digest", "feedback"]`
    in `GET /api/v1/health` `capabilities`.
  - Scopes historical table queries (`judgements`, `digested`, `posted`,
    `feedback`) across all three endpoints to currently loaded visible profiles
    so removed/renamed hidden profiles cannot leak verdicts, dates, or stats.
- **`tiny_http` hardening (`crates/researcher/src/stream.rs`)**:
  - Routed `PaperDetail`, `Digest`, and `Feedback` through `HeavySlots` (4-slot
    cap -> `503 busy` with `Retry-After: 1`) and the `4.5 s` `SHORT_API_TIMEOUT`
    `progress_handler` deadline (`504 timeout`) plus `5 s` API `busy_timeout`.

## Decisions (and why)

- **Scope historical table queries unconditionally to currently loaded visible
  profiles**: matches `portal.rs` (`judged_per_day`, `flags`), `papers.rs`, and
  `match labels --from-feedback`, guarantees nullable `project` always resolves
  against on-disk profiles, and prevents removed/renamed private profiles from
  leaking even if an operator omits `exclude_projects` after deleting a profile
  file. Reopen only if an operator specifically needs an API view of verdicts
  for deleted profile files.
- **Let `GET /api/v1/feedback` return `200 OK` with `"model": null` when no
  judge model is configured**: matches `docs/research-portal.md` Section 2.3
  (`Response (200 OK)` without `or 503 no_model`), because `posted` and
  `feedback` queries do not depend on a model name.
- **Digest judgement selection priority in `mode=date`**: prefer `(same model,
  current prompt, matching digested verdict)`, then `(same model, matching
  digested verdict)` before current-prompt verdicts that changed to `none`, so
  historical digests keep the reason/mechanism that produced the digested flag
  and mark `current_prompt: false` after a profile edit drops the paper.

## Ruled out

- **Standalone HTML pages or `source = 'web'` feedback writes in `researcher serve`**:
  ruled out per `docs/research-portal.md` Section 5 and Section 6 item 5; UI
  views ship in `AB-577b` inside `autobahn-server`'s Svelte app and flag triage
  stays in `autobahn`'s proposed-task inbox. Reopen only if unmapped profiles
  without an autobahn project require browser-based labelling.
- **Separate SQLite pending query duplicating `digest::pending`**: ruled out in
  favour of extending `digest::Flag` with `mechanism` and `prompt` and sharing
  `digest::pending_for_profiles` between `match digest` and `GET /api/v1/digest`.

## Verification

- Gates (run with `ulimit -n 4096` and `GIT_CONFIG_*` unset):
  - `cargo fmt --all -- --check`: pass
  - `cargo clippy --locked --workspace --all-targets -- -D warnings`: pass
  - `cargo test --locked -p researcher`: pass (173 lib + 3 bin + 9 `tests/api` +
    85 `tests/autobahn` + 12 `tests/contract` + 6 `tests/gcs` + 7 passed / 1
    ignored `tests/instance` + 3 `tests/labels` + 65 `tests/oai` + 7
    `tests/papers` + 25 `tests/portal` + 1 `tests/stats` + 8 `tests/stream`)
  - `bash crates/researcher/tests/scripts.sh`: pass
- Mutation checks (14 mutations applied individually against external backups in
  `/tmp/ab-1231-mut-bak`, each observed red with `exit=101`, then restored):
  - Allowing `vN` suffix in `is_unversioned_arxiv_id`, forbidding `/` in
    `PaperDetail` classification, returning `unknown_route` instead of
    `not_found`, dropping `profile IN` scoping on `paper_detail` judgements, and
    dropping `model == ctx.model` on `is_current_prompt` each failed
    `paper_detail_returns_metadata_mirror_verdicts_posted_feedback_old_style_ids_and_scoping`.
  - Removing `LIMIT {MAX_DIGEST_DATES}`, swapping `digest_feedback_bucket`, and
    dropping `profile IN` scoping on `available_dates` each failed
    `digest_endpoint_covers_dates_cap_pending_ordering_and_exclude_projects`.
  - Ignoring `profiles` in `digest::pending_for_profiles` failed
    `digest::tests::pending_returns_mechanism_and_prompt_and_scopes_to_profiles`.
  - Including `answered_none` in `overall_precision`, dropping the
    `reasons_limit` cap, and flipping `rowid DESC` to `rowid ASC` each failed
    `feedback_endpoint_computes_precision_recall_reasons_limit_date_bounds_and_exclude_projects`.
  - Routing `PaperDetail`/`Digest`/`Feedback` to `overview_papers_timeout` (9 s)
    instead of `short_timeout` (4.5 s) failed
    `stream::tests::progress_handler_interrupts_api_and_portal_with_504_while_stream_and_health_succeed`.
  - Bypassing `HeavySlots` for `PaperDetail`/`Digest`/`Feedback` failed
    `stream::tests::heavy_query_cap_returns_503_busy_while_stream_and_health_stay_responsive`.

## Left to do

- Lead bumps `crates/researcher/Cargo.toml` to `0.9.5` after `v0.1.29` (with
  `researcher 0.9.4`) merges.
- `AB-577b`: `autobahn-server` Svelte views (`/research/papers/{*id}`,
  `/research/digest`, `/research/feedback` and `.json` siblings) plus cross-crate
  contract tests.
