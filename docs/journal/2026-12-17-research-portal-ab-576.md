---
status: shipped
opened: 2026-12-17
updated: 2026-12-17
task: AB-576
branch: task/ab-576
prs: []
commits: [7ec8f78b, 29811d75]
---

# Research portal AB-576: `runs` table, fast mirror summary, `/api/v1/runs`, and Runs/Mirror section on `/research`

Related:
- [docs/research-portal.md](../../docs/research-portal.md) (Sections 2.3, 4.3, and 6 item 4)
- [Research portal in the autobahn web UI: design](2026-12-16-research-portal-design.md)
- [Research portal P1: `researcher serve` JSON API v1 and `tiny_http` hardening](2026-12-16-research-portal-api-v1.md)
- [Research portal P2a: `autobahn-server` `--researcher-url`, `ResearchClient`, batch task join, nav tab, `/research` and `/research/day` Svelte pages](2026-12-16-research-portal-p2a.md)

## Goal

Implement Step `AB-576` of the unified research portal (`docs/research-portal.md`
Section 6 item 4): bump `researcher`'s SQLite schema to v12 with an additive
`runs` table, instrument `judge::run_judge`, `mirror::run_index`,
`mirror::run_fetch`, and `scripts/daily.sh` (via a new `researcher run
start|finish` subcommand) to record run rows, add `GET /api/v1/runs` in
`researcher serve` (advertised in `/api/v1/health` `capabilities`) with stale
unfinished run abandonment and fast SQLite mirror aggregates (never calling
`mirror::wanted` per request), and wire `autobahn-server`'s `/research` +
`/research.json` to fetch `/api/v1/runs` in parallel with `/api/v1/overview`,
degrading cleanly to `runs: null` on `404 unknown_route` / non-JSON `404` and
rendering the Runs & Mirror section in `Research.svelte`.

## What landed

- **Schema v12 and `runs` module** (`crates/researcher/src/{db,runs,lib}.rs`,
  `7ec8f78b`):
  - Bumped `SCHEMA_VERSION` from `11` to `12` with additive `RUNS_SCHEMA`
    (`runs (id, kind, started_at, finished_at, updated_at, done, total, url,
    status)` and `runs_kind_id ON runs (kind, id DESC)`), migrating versions
    `0` and `3..=11` in place without altering existing tables.
  - Added `crates/researcher/src/runs.rs` with `start`, `update_progress`,
    `finish`, `strip_url_userinfo` (both `Url::parse` and fallback authority
    stripping so credentials never reach SQLite or API responses while
    preserving `@` in paths/queries), `load_runs_data` (reclassifying
    unfinished `running` rows whose `updated_at` exceeds `JUDGE_STALE_SECS =
    1800` or `DAILY_STALE_SECS = 21600` / `MIRROR_STALE_SECS = 21600` as
    `abandoned` rather than `current`), and `load_mirror_summary` (O(1)
    `EXISTS` check returning `None` when `pdfs` and `gcs_objects` are empty,
    followed by single-table aggregates on `pdfs` and `texts` plus an indexed
    lookup of the latest `kind = 'mirror'` row in `runs`).
- **Instrumentation and `researcher run start|finish`**
  (`crates/researcher/src/{judge,mirror,main}.rs`,
  `crates/researcher/scripts/daily.sh`, `7ec8f78b`, `29811d75`):
  - `judge::run_judge` records a `kind = 'judge'` row on start (with
    `server.base_url()` stripped of userinfo), updates `done`/`updated_at`
    every 100 pairs inside `run_jobs`, and records `finished_at` + final
    `status` (`ok`, `failed`, or `stopped`) on exit (including error paths).
  - `mirror::run_index` and `mirror::run_fetch` record `kind = 'mirror'` rows
    with `wanted` count in `total` and mirrored wanted count
    (`initially_fetched + report.fetched`) in `done`, updating `updated_at` /
    `done` during execution and finishing with `ok`/`failed`/`stopped`.
  - Added `researcher run start <daily|judge|mirror> [--done N] [--total N]
    [--url URL]` (printing the inserted row id) and `researcher run finish <id>
    [--status ok|failed] [--done N] [--total N]`.
  - Wired `crates/researcher/scripts/daily.sh` to call `run start daily` before
    `fetch` and `run finish <id> --status ok|failed` on exit (logging and
    continuing if `run start` fails so telemetry never blocks daily runs).
- **`GET /api/v1/runs` in `researcher serve`**
  (`crates/researcher/src/{api,stream}.rs`, `7ec8f78b`):
  - Added `ApiRoute::Runs` behind the 4-slot heavy-query cap and
    `SHORT_API_TIMEOUT` (`4.5 s` SQLite `progress_handler` deadline),
    advertised `"runs"` in `CAPABILITIES` (`/api/v1/health`), validated
    `limit` (`1..=100`, default `20`) and `kind` (`judge|daily|mirror`), and
    returned `200 OK` even when no judge model is configured.
- **`autobahn-server` parallel fetch, degradation, and `Research.svelte`**
  (`crates/autobahn-server/src/web/{research_client,research,app}.rs`,
  `web/src/{lib/research.ts,lib/types/api.ts,pages/Research.svelte}`,
  `crates/autobahn-server/web-dist/`, `7ec8f78b`):
  - Added local `#[serde(default)]` wire structs (`RunsWire`, `RunSlotWire`,
    `RunRowWire`, `MirrorSummaryWire`), `RunsQuery`, `strip_url_userinfo`, and
    `ResearchClient::runs` (`5 s` timeout).
  - Updated `research_overview_data` to call `tokio::join!(client.overview(&query),
    client.runs(&runs_query))`, degrading cleanly to `200 OK` with `runs: null`
    and `runs_note: "Run status requires a newer researcher serve."` on
    `ResearchError::NotImplemented` (`404 unknown_route` or pre-P1 non-JSON
    `404`), and `runs_note: "Run status is temporarily unavailable."` (with
    `tracing::warn!`) on other optional `/api/v1/runs` failures.
  - Added `ResearchRunRow`, `ResearchRunSlot`, `ResearchMirrorSummary`,
    `ResearchRunsData`, and `runs`/`runs_note` on `ResearchOverviewData` with
    regenerated `ts-rs` bindings.
  - Rendered the `Runs & Mirror` section in `Research.svelte` (active/last
    judge and daily runs, mirror PDF/byte/wanted/text summary, collapsible
    recent runs table, sanitized URLs rendered as `<code>`, zero `{@html}`,
    unchanged `CSP`) and rebuilt `web-dist/`.
- **Tests and docs** (`crates/researcher/tests/{api,portal_contract}.rs`,
  `crates/researcher/tests/scripts.sh`,
  `crates/autobahn-server/tests/research_portal.rs`,
  `web/test/research.test.ts`, `docs/design.md`,
  `crates/researcher/README.md`, `CHANGELOG.md`):
  - Added unit, binary CLI, HTTP API, cross-crate contract (including older and
    newer wire payload fixtures), parallel-barrier + degradation router, script,
    and vitest tests.
  - Fixed FD leakage in `crates/researcher/tests/api.rs`'s `Fixture` (added
    `Drop` calling `server.stop()` and a 4-fixture concurrency cap so
    `tests/api.rs` stays under macOS's default `ulimit -n 256`).

## Decisions (and why)

- **Mirror `done` tracks total mirrored wanted papers (`initially_fetched +
  report.fetched`) alongside `total = wanted`**: `mirror index` does not
  download PDFs yet records a `mirror` row alongside `mirror fetch`. Keeping
  both `done` and `total` in the same unit (mirrored wanted papers / total
  wanted papers, matching `mirror::Status`) ensures `mirror fetch --limit N`
  and `mirror index` display coherent progress against `total`.
- **Reclassify stale unfinished `running` rows as `abandoned` on read and place
  them in `last` when they are the newest non-current run**: `researcher serve`
  opens `researcher.db` read-only and cannot update rows. Showing an abandoned
  run in `last` (while keeping `current: null`) immediately surfaces a
  `SIGKILL`ed judge or daily run instead of hiding it behind an older `ok` run.
- **Degrade any optional `/api/v1/runs` failure on `/research`**: `/api/v1/runs`
  is an optional sub-endpoint; returning `200 OK` with `runs: null` and a muted
  `runs_note` on `404 unknown_route`/plain-text `404` ("requires a newer
  researcher serve") or transient 5xx/timeout ("temporarily unavailable")
  prevents discarding a completed `/api/v1/overview` response.

## Ruled out

- **Calling `mirror::wanted` inside `GET /api/v1/runs`**: ruled out by
  `docs/research-portal.md` Section 2.3 because `mirror::wanted` joins
  `papers`, `paper_categories`, `gcs_objects`, and `pdfs` and allocates a full
  `Vec<Wanted>`. Reopen only if an indexed materialized view or incremental
  trigger table is added later.
- **Standalone HTML for Runs & Mirror in `researcher serve`**: ruled out by
  `docs/research-portal.md` Section 5 (standalone HTML in `researcher serve`
  stays frozen). Reopen only if standalone consumer installs stop using
  `autobahn-server` and explicitly need run tracking in HTML.

## Verification

Gates run on `29811d75`:

- `cargo fmt --all -- --check`: pass (exit 0).
- `cargo clippy --locked --workspace --all-targets -- -D warnings`: pass (exit 0).
- `ulimit -n 4096 && cargo test --locked -p researcher`: pass (exit 0; 181 lib +
  4 main + 11 `api` + 85 `autobahn` + 12 `contract` + 6 `gcs` + 7 `instance` +
  3 `labels` + 65 `oai` + 7 `papers` + 25 `portal` + 3 `portal_contract` + 1
  `stats` + 8 `stream`; note macOS default soft `ulimit -n 256` causes
  `tests/portal.rs`'s 25 concurrent 8-thread WAL servers to hit `EMFILE`, so
  `ulimit -n 4096` was set for the run).
- `cargo test --locked -p autobahn-server`: pass (exit 0 across all unit and
  integration test binaries, including 82 lib, 8 main, 11 `research_portal`,
  80 `web`).
- `bash crates/researcher/tests/scripts.sh`: pass (exit 0).
- `./scripts/ci-web.sh`: pass (exit 0; eslint, prettier, svelte-check 0 errors
  / 0 warnings, vitest 13 files / 206 tests passed, vite build, `web-dist`
  matches source).

Mutation checks (13/13 caught and restored on `7ec8f78b`):

1. `M1` (`judge.rs` finish `done` -> `0`): caught by `judge::tests::judge_run_records_runs_row_with_done_total_and_strips_userinfo`.
2. `M2` (`judge.rs` remove 100-pair `update_progress`): caught by `judge::tests::judge_run_updates_runs_progress_every_100_pairs`.
3. `M3` (`runs.rs` disable `strip_url_userinfo`): caught by `judge::tests::judge_run_records_runs_row_with_done_total_and_strips_userinfo`.
4. `M4` (`runs.rs` disable `is_stale` check): caught by `api::runs_endpoint_returns_slots_stale_abandonment_userinfo_stripping_and_fast_mirror_summary`.
5. `M5` (`runs.rs` remove empty `pdfs`/`gcs_objects` -> `None` guard): caught by `api::runs_endpoint_returns_slots_stale_abandonment_userinfo_stripping_and_fast_mirror_summary`.
6. `M6` (`mirror.rs` `run_fetch` `final_done` -> `0`): caught by `mirror::tests::mirror_index_and_fetch_record_mirror_runs_with_wanted_and_fetched`.
7. `M7` (`db.rs` drop `{RUNS_SCHEMA}` from v11 migration): caught by `db::tests::version_11_gains_the_runs_table`.
8. `M8` (`api.rs` drop `"runs"` from `CAPABILITIES`): caught by `api::health_reports_status_without_model_and_with_profiles_error`.
9. `M9` (`scripts/daily.sh` always pass `--status ok`): caught by `bash crates/researcher/tests/scripts.sh`.
10. `M10` (`web/research.rs` sequential `.await` instead of `tokio::join!`): caught by `research_portal::research_overview_fetches_runs_in_parallel_and_degrades_cleanly_on_404_and_errors`.
11. `M11` (`web/research.rs` propagate `NotImplemented` instead of degrading): caught by `research_portal::research_overview_fetches_runs_in_parallel_and_degrades_cleanly_on_404_and_errors`.
12. `M12` (`web/research.rs` skip `strip_url_userinfo` in `map_run_row`): caught by `research_portal::research_overview_fetches_runs_in_parallel_and_degrades_cleanly_on_404_and_errors`.
13. `M13` (`web/src/pages/Research.svelte` omit `runs_note` paragraph): caught by `vitest` (`test/research.test.ts`).

## Left to do

- Operational follow-up (`docs/research-portal.md` Section 6 item 6): deploy the
  new `researcher` and `autobahn-server` builds and enable
  `AUTOBAHN_RESEARCHER_URL` in `/etc/autobahn/server.env`.
