# Design: Research portal in the autobahn web UI

Status: shipped in autobahn-server 0.1.30 and researcher 0.9.5 (design AB-1170,
2026-12-16; `docs/journal/2026-12-16-research-portal-design.md`).

Owner decision (2026-12-16): unify the research portal into `autobahn-server`'s
Svelte web UI using **Option B**:

- `researcher serve` stays its own process and continues to own
  `researcher.db` (1M+ papers), `profiles-repo` on disk, `/stream`, and the
  planned `AB-565` write API. It exposes a versioned, read-only JSON API
  (`/api/v1/*`) for the portal views.
- `autobahn-server` takes an optional `--researcher-url` (and
  `AUTOBAHN_RESEARCHER_URL`) and renders `/research/*` pages in its Svelte web
  UI (`web/src/pages/*.svelte`, embedded via `crates/autobahn-server/web-dist/`
  and `build.rs`, typed with `ts-rs`, served through `app::shell` plus matching
  `.json` endpoints), behind a `Research` navigation tab. It shares the theme
  stylesheet, CSP, `Host` allowlist, and `--ui-exclude-project` visibility
  boundary, and joins live `autobahn` task and inbox state directly.

This replaces the standalone server-rendered HTML plan for the later portal
pages in `crates/researcher/docs/design-feedback.md` ("Web UI" and steps 5–6 of
its build order) and drops the unauthenticated web feedback form because
`autobahn`'s proposed-task inbox (`AB-545`, `AB-566`, `AB-551`) handles flag
triage with actor identity.

---

## 1. Verified current state

All file paths, routes, tables, symbols, and measurements below were verified
against the tree on 2026-12-16.

### 1.1 `crates/researcher` (`v0.9.4`, SQLite schema v11)

- **Storage (`crates/researcher/src/db.rs`)**: `SCHEMA_VERSION = 11`. Tables:
  - `papers` (primary key `id`, `papers_submitted` index on `submitted`,
    `seq` + `papers_seq_index` + `papers_seq` + triggers from v9),
    `paper_categories` (`paper_categories_category` index).
  - `harvests`, `harvest_subsets`, `oai_sets`.
  - `gcs_objects` (`gcs_objects_name` index), `gcs_prefixes`, `pdfs`, `texts`.
  - `judgements` (primary key `(paper_id, profile, model, prompt)`, plus
    `mechanism` column from v8 and non-versioned partial index
    `judgements_flags` on `(model, profile, prompt, paper_id, verdict) WHERE
    verdict IN ('strong', 'weak')` created opportunistically by `Db::open`).
  - `digested` (`(paper_id, profile)` -> `verdict`, `digest`), `stream_cursors`.
  - `posted` (`(paper_id, profile)` -> `task_ref`, `kind`, `verdict`, `prompt`,
    `posted_at`; unique index `posted_task` on `task_ref`).
  - `feedback` (`paper_id`, `profile`, `source`, `answer`, `reason`,
    `task_ref`, `client`, `answered_at`; `feedback_pair` index and unique
    `feedback_task` index).
  - There is **no `runs` table** yet.
- **HTTP server (`crates/researcher/src/stream.rs`)**:
  - `stream::Server` runs synchronous `tiny_http` (`0.12.0`) on
    `SERVE_THREADS = 4` OS worker threads. `crates/researcher/Cargo.toml` has
    no async runtime (`tokio` is in `[dev-dependencies]` only) and does not
    depend on `autobahn-types`.
  - Each worker thread holds its own read-only `rusqlite::Connection` opened by
    `stream::open_read_only` (`SQLITE_OPEN_READ_ONLY | SQLITE_OPEN_NO_MUTEX`,
    30 s `busy_timeout`, verifying `user_version == SCHEMA_VERSION` at startup
    and never running migrations).
  - Per-request panics in `stream::respond` are caught with
    `std::panic::catch_unwind` so worker threads survive.
  - Default listen address is `DEFAULT_LISTEN = "127.0.0.1:8095"`.
    `crates/researcher/debian/researcher-serve.service` starts
    `researcher --instance /var/lib/researcher serve --listen ${LISTEN}` from
    `/etc/researcher/serve.env`. `serve --token-file` (env
    `RESEARCHER_API_TOKEN_FILE`, AB-6235) makes every `/api/v1` route but
    `/api/v1/health` answer `401 unauthorized` without
    `Authorization: Bearer <token>`; `/stream` and the HTML pages stay open.
    Without it there is no authentication.
- **Existing routes in `stream::respond`, `portal::route`
  (`crates/researcher/src/portal.rs`), and `papers::page`
  (`crates/researcher/src/papers.rs`)**:
  - `GET /stream?after=<seq>&limit=<n>` (`application/x-ndjson`,
    `DEFAULT_LIMIT = 1000`, `MAX_LIMIT = 10_000`) — metadata replication stream
    for consumer instances (`fetch --from`).
  - `GET /` and `GET /days` — progress page (server-rendered HTML, inline CSS,
    no JS, `<meta http-equiv=refresh content="30">` unless table params are
    set):
    - Judge activity "now" line (`portal::activity`, `RECENT_MINUTES = 10`):
      verdicts stored in the last 10 minutes (any model), rate, latest verdict
      timestamp, and remaining unjudged pairs in the shown weeks with ETA.
    - Totals for 7 days, 30 days, and all time (papers, strong/weak flags,
      flags with a `task_ref`; all-time papers uses `SELECT count(*) FROM
      papers` for an index scan instead of scanning the full table).
    - Two inline SVG calendar heatmaps via `heatmap::grid`
      (`crates/researcher/src/heatmap.rs`, ported from `web/src/lib/heatmap.ts`):
      papers per submission day and flags per day over `weeks` (`DEFAULT_WEEKS =
      26`, `MAX_WEEKS = 156`) ending at `until` (default today UTC). Squares
      link to `/day/<YYYY-MM-DD>` with tooltips showing papers, judged/expected
      pairs, strong/weak counts, and harvest state (`Final`, `Pending`,
      `NoLog`).
    - Flag table (`PAGE_ROWS = 200`): all strong and weak flags under current
      prompts with `project`, `verdict`, `title` (linked to arXiv),
      `submitted`, and `task` (task ref linked to `[autobahn] url`, `awaiting`
      via `post::awaiting_task`, or blank). Supports `?sort=`, `?order=`,
      `?project=`, `?verdict=`, `?task=`, `?q=`, `?page=`.
  - `GET /day/<YYYY-MM-DD>` — all strong and weak flags of one UTC submission
    day grouped by profile, strong first, then `highlight_order`.
  - `GET /papers` (shipped in `AB-575`, commit `e39cb4be`) — stored papers
    newest submission first (`PAGE_PAPERS = 50`, `MAX_SEARCH = 200` bytes),
    excluding deleted and untitled rows, filtered by `?title=`, `?author=`,
    `?category=`, `?since=`, `?until=`, `?page=`. Uses `LIKE ... ESCAPE '\'`
    with no FTS5 and no total count (`LIMIT 51` to detect `has_more`). Displays
    categories, collapsible abstract, and current-prompt verdicts across all
    profiles.
  - All portal pages reload profiles from `Portal::profiles` on every request
    (`judge::load_prompts` + `judge::profile_projects`), return `503`
    (`NoModel`) when no model is configured, `400` on invalid/unknown params or
    dates outside `MIN_YEAR = 1000..=MAX_YEAR = 9999`, and `405` on non-GET.
  - Recorded measurements in `crates/researcher/README.md` (measured on copies
    of ~1.08M-paper databases; warm page cache noted for `/papers` and
    `db.rs:308`): `/` median 1.06 s (0.33–4.1 s
    under load), `/?weeks=156` 2.2–6.4 s, `/day/<date>` 0.04–0.12 s, `/papers`
    0.002 s unfiltered, 0.70 s no-match title search, 0.71 s no-match author
    search, 0.87 s `category=cs.LG`, 0.96 s `page=20000`, 1.38 s per request
    with 4 concurrent no-match title searches; `post::CANDIDATES` for 14
    profiles took 4.6–7.6 ms with `judgements_flags` (`crates/researcher/src/db.rs:310-311`).
- **Feedback integration (`AB-566`, `crates/researcher/src/post.rs`)**:
  `match post` creates backlog tasks (proposed once the actor is held per
  `AB-551`) labelled `research-flag` and `research-<profile>`, instructing
  leads to add a progress note and accept (`relevant`) or decline/cancel
  (`not-relevant`). `post::answer` reads `task_accepted` and `task_updated`
  (`declined: true`) events (with legacy label/completion fallback) into
  `feedback`.
- **Not built yet in `researcher`**: `runs` table and `researcher run
  start|finish`, mirror/daily/judge run progress display (`AB-576`), paper
  detail view, digest view, feedback/precision stats view (`AB-577`), any
  `/api/*` JSON routes, and the planned `AB-565` write API.

### 1.2 `crates/autobahn-server` web UI (`v0.1.28`)

- **Router and auth boundary (`crates/autobahn-server/src/api.rs`,
  `crates/autobahn-server/src/web/mod.rs`)**:
  - `web::router(hosts, config.ui_exclude_projects)` is merged into
    `api::router` outside the `authenticate` bearer-token layer (`api.rs:104`).
    Unknown paths fall through to the authenticated fallback (`401` without a
    token, `404` with one).
  - Every UI request passes `api::host_allowed` (IP literals, `localhost`,
    `127.0.0.1`, `::1`, plus `--allowed-host` / `AUTOBAHN_ALLOWED_HOSTS`),
    returning `403 Forbidden` otherwise. Only `GET` (and `HEAD`) is routed.
  - All reads run as the fixed in-memory admin `viewer()`
    (`crates/autobahn-server/src/web/mod.rs:129-141`, `is_admin: true`,
    `can_accept: false`, `can_claim: false`).
  - `Hidden::load` (`crates/autobahn-server/src/web/mod.rs:268-311`) enforces `--ui-exclude-project` /
    `AUTOBAHN_UI_EXCLUDE_PROJECTS` (defaulting to `--metrics-exclude-project`),
    currently expanding configured keys through `svc.get_project` (resolving an
    old key to its current `p.key`) and `svc.keys_merged_into` (projects with
    `merged_into` pointing to a hidden project), though it does not yet load
    former rename aliases from `project_key_aliases` (addressed in Section 4.1).
- **Security headers (`crates/autobahn-server/src/web/mod.rs:44-45,174-185`)**:
  - `Content-Security-Policy`: `default-src 'none'; script-src 'self';
    style-src 'self' 'unsafe-inline'; base-uri 'none'; form-action 'none';
    frame-ancestors 'none'`
  - `X-Content-Type-Options: nosniff`
  - `Referrer-Policy: no-referrer`
- **Svelte + Vite + `ts-rs` architecture
  (`docs/journal/2026-12-10-web-ui-svelte.md`, `web/`,
  `crates/autobahn-server/build.rs`, `crates/autobahn-server/src/web/app.rs`)**:
  - Multi-page app (no client-side SPA router): each page has a Vite HTML entry
    (`web/<page>.html` in `web/vite.config.ts`) and TypeScript entry
    (`web/src/<page>.ts`) mounting a Svelte 5 component
    (`web/src/pages/<Page>.svelte`) wrapped in `web/src/lib/Layout.svelte`.
  - Built output is committed to `crates/autobahn-server/web-dist/` and
    embedded by `crates/autobahn-server/build.rs` into `WEB_ASSETS` and
    `THEME_CSS_PATH`, so `cargo build` and `cargo test` need no Node.
    `scripts/ci-web.sh` runs eslint, prettier, svelte-check, vitest (including
    `web/test/dist.test.ts`), `vite build`, and diffs against committed
    `web-dist/`.
  - `web/src/theme.css` (light and `prefers-color-scheme: dark`, including
    `--heat-0`..`--heat-4` for `web/src/lib/Heatmap.svelte` and `heatmap.ts`)
    is linked first into every shell by `themeLink()` in `vite.config.ts`.
  - **Shell + `.json` pattern**: each page handler builds one Rust struct,
    passes it to `app::shell("<page>.html", &data)`, which substitutes
    `<!--autobahn:data-->` with `<script type="application/json"
    id="autobahn-data">…</script>` via `usage::safe_json` (escaping `<`, `>`,
    `&`). `web/src/lib/data.ts` (`pageData<T>()`) parses it. Matching `.json`
    endpoints call the same builder and return `usage::json_response`.
  - **Type generation**: structs in `web/app.rs` and `web/usage.rs` derive
    `#[cfg_attr(test, derive(ts_rs::TS))]`, generating
    `web/src/lib/types/api.ts`, enforced by `app::tests::ts_bindings_are_current`.
  - **Ported vs remaining Askama pages**: `/`, `/inbox`, `/activity`, `/usage`,
    `/p/{key}` (which exposes `/p/{key}/usage.json`, not `/p/{key}.json`),
    `/p/{key}/about`, `/d/{project}/{*path}` (and their `.json`
    endpoints) are Svelte. Only `/t/{reference}` (`templates/web/task.html`)
    and `WebError` (`templates/web/error.html`, both extending
    `templates/web/base.html`) still use Askama. New pages must not use Askama.
  - **Dependencies**: `crates/autobahn-server/Cargo.toml` currently has
    `reqwest` only in `[dev-dependencies]`; there is no `--researcher-url`
    flag yet.

---

## 2. JSON API contract in `researcher serve`

All new portal endpoints in `researcher serve` are read-only `GET` routes under
`/api/v1/`, returning `Content-Type: application/json; charset=utf-8`. Non-GET
requests return `405 Method Not Allowed`.

### 2.1 Wire types, versioning, and compatibility

- **Choice: local versioned structs in each crate, NOT `autobahn-types`.**
  - `crates/researcher` is versioned and packaged independently (`0.9.4` vs
    workspace `0.1.28`), does not depend on `autobahn-types`, and is upgraded
    on its own schedule from `autobahn-server`.
  - Sharing structs via `autobahn-types` creates a false impression of lockstep
    compatibility: renaming a field compiles across the workspace while
    breaking a running `autobahn-server` talking to an older `researcher serve`
    (or vice versa). Moreover, `autobahn-server`'s Svelte view structs in
    `web/app.rs` (which carry live task status, relative ages, and `ts-rs`
    derives) are richer than `researcher`'s raw wire payloads.
  - Instead, `crates/researcher/src/api.rs` defines the serialized response
    types and `crates/autobahn-server/src/web/research_client.rs` defines the
    deserialized client types. A workspace contract test in
    `crates/researcher/tests/` (where `autobahn-server` is already a
    dev-dependency alongside `crates/researcher/tests/contract.rs`, avoiding a
    reverse dev-dependency in `crates/autobahn-server/Cargo.toml`) starts an
    in-process `researcher::stream::Server`, exercises every `/api/v1/*`
    endpoint through `autobahn-server`'s client, and includes fixture tests for
    older payloads (missing optional fields) and newer payloads (extra unknown
    fields).
  - **Reopen condition**: move wire types to `autobahn-types` (or a dedicated
    `researcher-types` crate) if a third consumer (e.g., `autobahn-client` or a
    CLI) needs the same `/api/v1/*` structs and schema drift occurs despite the
    contract test.
- **Explicit versioning and compatibility rules**:
  - Path prefix `/api/v1/…` plus `"api_version": 1` on every JSON response
    (including error responses).
  - Additive changes stay in `v1`: new optional response fields, new optional
    query parameters, new endpoints.
  - `autobahn-server`'s wire deserializers **never** use
    `#[serde(deny_unknown_fields)]`, put `#[serde(default)]` on optional or
    added fields, and deserialize open string vocabularies (`verdict`,
    `harvest_state`, `run_kind`, `run_status`, `answer`) as `String` or an enum
    with `#[serde(other)] Unknown`.
  - Breaking changes (removing/renaming fields or changing field types) require
    `/api/v2/…` while retaining `/api/v1/…` until `autobahn-server` upgrades.
- **Error envelope**: every non-2xx `/api/v1/*` response returns:
  ```json
  {
    "api_version": 1,
    "error": {
      "code": "bad_request | not_found | unknown_route | no_model | method_not_allowed | timeout | busy | internal",
      "message": "human-readable detail"
    }
  }
  ```
  Status mapping: `400` (`bad_request`), `404` (`not_found` exclusively for a
  missing resource such as an unknown paper ID; `unknown_route` for an
  unrecognized `/api/v1/*` path so `autobahn-server` can distinguish a missing
  paper from an endpoint not yet implemented by an older `researcher serve`;
  note pre-P1 `researcher serve` returns plain-text `404` per
  `crates/researcher/src/stream.rs:377-383`), `405` (`method_not_allowed`),
  `503` (`no_model`, or `busy` with `Retry-After: 1`), `504` (`timeout`),
  `500` (`internal`).

### 2.2 Common query parameters and field conventions

- `exclude_projects`: optional comma-separated list of autobahn project keys
  (case-insensitive, trimmed; e.g. `exclude_projects=SECRET,OLD_SECRET`).
  Supported on every profile-bearing endpoint (`/api/v1/overview`,
  `/api/v1/day/{date}`, `/api/v1/papers`, `/api/v1/papers/{*id}`,
  `/api/v1/digest`, `/api/v1/feedback`). `researcher` drops matching profiles
  (those whose `autobahn` key matches any entry, case-insensitively) **before**
  computing counts, heatmaps, filter lists, pagination, verdicts, digest items,
  or feedback statistics. On endpoints that read historical tables
  (`/api/v1/papers/{*id}`, `/api/v1/digest`, `/api/v1/feedback`), rows are
  scoped to the currently loaded visible profiles (at minimum whenever
  `exclude_projects` is non-empty) so a profile previously associated with a
  hidden project and later removed or renamed in `profiles-repo` cannot leak
  historical verdicts or statistics.
- Nullable `"project"` (`string | null`): across every profile, flag, verdict,
  posted, digest, and feedback object below, `"project"` is the profile's
  configured `autobahn` key or `null` when `autobahn = None`. Endpoints **must
  not** copy `portal.rs:916-921`'s fallback of substituting the profile name
  for an unset project key (which would produce broken `/p/<profile>` links and
  could collide with an excluded project key).
- Unknown query parameters return `400 bad_request` (matching existing
  `portal::parse_days_query` and `papers::parse_query` behaviour).

### 2.3 Endpoints

#### `GET /api/v1/health`
Always returns `200 OK` when `researcher serve` is running (even if no judge
model is configured or the profiles directory has an error, reporting those
conditions in fields instead of `503`/`500`). Used for diagnostics and optional
capability discovery; `autobahn-server` does not call it on every page load.

```json
{
  "api_version": 1,
  "service": "researcher",
  "version": "0.9.5",
  "schema_version": 11,
  "model": "example/model-7b",
  "profiles_count": 12,
  "profiles_error": null,
  "posting_enabled": true,
  "post_from": "2026-12-15",
  "capabilities": ["overview", "day", "papers", "runs", "paper_detail", "digest", "feedback"]
}
```
Each implementation phase adds its capability string (`runs` in `AB-576`;
`paper_detail`, `digest`, `feedback` in `AB-577`).

#### `GET /api/v1/overview`
Backs `/research` (the structured data behind `portal.rs`'s `/` page, without
pre-rendered SVG so `autobahn-server`'s Svelte `Heatmap` renders it using
`theme.css`).

- **Query params**:
  - `weeks`: integer `1..=156` (clamped at `MAX_WEEKS = 156`, default `26`).
  - `until`: `YYYY-MM-DD` (years `1000..=9999`, default today UTC).
  - `sort`: `project | verdict | title | submitted | task` (default `submitted`).
  - `order`: `asc | desc` (default `desc` for `submitted`, `asc` otherwise).
  - `project`: project key or profile name (must match a non-excluded profile,
    else `400`).
  - `verdict`: `strong | weak`.
  - `task`: `posted | awaiting | none`.
  - `q`: case-insensitive title substring (max `200` bytes).
  - `page`: integer `>= 1` (default `1`).
  - `page_size`: integer `1..=200` (default `200`).
  - `exclude_projects`: optional comma-separated project keys.
- **Response** (`200 OK`, or `503 no_model`):
  ```json
  {
    "api_version": 1,
    "generated_at": "2026-12-16T18:00:00Z",
    "model": "example/model-7b",
    "profiles": [
      { "name": "valuecache", "project": "CACHE", "title": "Value Cache" }
    ],
    "posting": {
      "enabled": true,
      "post_from": "2026-12-15",
      "rule": "A flag awaits a task from 2026-12-15 ..."
    },
    "activity": {
      "recent_minutes": 10,
      "recent_judged": 142,
      "rate_per_min": 14.2,
      "latest_judged_at": "2026-12-16T17:59:41Z",
      "remaining_pairs_in_window": 480,
      "eta_seconds": 2028
    },
    "totals": {
      "days_7":  { "papers": 3210, "strong": 12, "weak": 95, "tasks": 107 },
      "days_30": { "papers": 12450, "strong": 48, "weak": 380, "tasks": 410 },
      "all_time": { "papers_stored": 1080000, "strong": 90, "weak": 740, "tasks": 512 }
    },
    "window": { "from": "2026-06-18", "until": "2026-12-16", "weeks": 26 },
    "days": [
      {
        "day": "2026-12-16",
        "papers": 410,
        "judged_pairs": 4920,
        "expected_pairs": 4920,
        "strong": 2,
        "weak": 14,
        "harvest_state": "pending",
        "harvest_final_days": 0,
        "harvest_required_days": 4
      }
    ],
    "flags": {
      "total_matching": 107,
      "page": 1,
      "page_size": 200,
      "total_pages": 1,
      "sort": "submitted",
      "order": "desc",
      "items": [
        {
          "day": "2026-12-16",
          "paper_id": "2612.00001",
          "title": "Adaptive Eviction for Flash Caches",
          "profile": "valuecache",
          "project": "CACHE",
          "verdict": "strong",
          "matches": ["Eviction policy"],
          "summary": "Replaces LRU with a learned admission filter in the slab layer.",
          "judged_at": "2026-12-16T03:12:04Z",
          "task_ref": "CACHE-12",
          "task_status": "posted",
          "feedback": null
        }
      ]
    }
  }
  ```
  Notes:
  - When `exclude_projects` is non-empty, `activity.recent_judged`,
    `activity.latest_judged_at`, and `activity.remaining_pairs_in_window` are
    scoped to non-excluded profiles so hidden project activity does not leak.
    Raw `papers` counts (public arXiv CC0 metadata) are unchanged.
  - `days` contains one row per UTC day in `[from, until]` (at most 1,092 rows
    at `weeks=156`, ~100 KB), carrying every value needed by `Heatmap.svelte`
    and its per-day tooltips.
  - `feedback` on each `FlagRow` is `null` or `{ "answer", "source", "reason",
    "answered_at" }` (latest non-`none` row in `feedback`, or latest row if
    only `none`).

#### `GET /api/v1/runs` (introduced in `AB-576`)
Backs the Runs & Mirror section on `/research`. Kept separate from
`/api/v1/overview` so `AB-576` ships independently and `/research` can fetch
both in parallel and degrade gracefully when talking to an older `researcher`.

- **Query params**:
  - `limit`: integer `1..=100` (default `20`) for `recent`.
  - `kind`: optional filter (`judge | daily | mirror`).
- **Response** (`200 OK`):
  ```json
  {
    "api_version": 1,
    "judge": {
      "current": null,
      "last": {
        "id": 42,
        "kind": "judge",
        "started_at": "2026-12-16T02:30:05Z",
        "finished_at": "2026-12-16T04:48:19Z",
        "updated_at": "2026-12-16T04:48:19Z",
        "done": 13200,
        "total": 13200,
        "url": "http://127.0.0.1:8090/v1",
        "status": "ok"
      }
    },
    "daily": { "current": null, "last": { "...": "..." } },
    "recent": [ { "...": "..." } ],
    "mirror": {
      "pdfs_stored": 420000,
      "pdfs_bytes": 1280000000000,
      "texts_ok": 410000,
      "texts_empty": 8500,
      "texts_failed": 1500,
      "last_target_wanted": 430000,
      "last_run_at": "2026-12-15T06:00:00Z"
    }
  }
  ```
- **Mirror runs**: `researcher-mirror.service` (daily at 06:00 UTC, running
  `mirror index` then `mirror fetch --jobs 2` through `mirror.sh`) records a
  `kind = 'mirror'` row per command, which `recent` and the `mirror` summary's
  `last_run_at` show. See the README's Debian package section.
- **Stale crashed runs and URL hygiene**: if a `judge` or `daily` process is
  killed with `SIGKILL` before recording `finished_at`, `/api/v1/runs` treats
  an unfinished row whose `updated_at` is older than a staleness threshold
  (e.g. 30 minutes for `judge`, 6 hours for `daily`) as stale/abandoned rather
  than reporting it in `current` indefinitely. Before storing or returning
  `runs.url`, strip any userinfo (`user:pass@`) so credentials never appear in
  SQLite or the portal.
- **Performance constraint on `mirror`**: `mirror::status`
  (`crates/researcher/src/mirror.rs:689`) calls `mirror::wanted`
  (`mirror.rs:357`), which joins `papers`, `paper_categories`, `gcs_objects`
  (~3M rows), and `pdfs`, sorts the full result, and allocates a `Vec<Wanted>`
  of every wanted paper in memory. `/api/v1/runs` **must not** run
  `mirror::wanted` per HTTP request. Instead, compute lightweight SQLite
  aggregates over `pdfs` and `texts` (returning `mirror: null` when `pdfs` and
  `gcs_objects` are empty), and read `last_target_wanted` from the latest
  `kind = 'mirror'` row in `runs` (recorded by `mirror index`/`mirror fetch`).

#### `GET /api/v1/day/{date}`
Backs `/research/day/<YYYY-MM-DD>`.

- **Path param**: `date` (`YYYY-MM-DD`, years `1000..=9999`, else `400`).
- **Query params**: `exclude_projects`.
- **Response** (`200 OK`, or `503 no_model`):
  ```json
  {
    "api_version": 1,
    "day": "2026-12-16",
    "model": "example/model-7b",
    "profiles_count": 12,
    "activity": { "...": "..." },
    "day_summary": {
      "papers": 410,
      "judged_pairs": 4920,
      "expected_pairs": 4920,
      "strong": 2,
      "weak": 14,
      "harvest_state": "pending",
      "harvest_final_days": 0,
      "harvest_required_days": 4
    },
    "groups": [
      {
        "profile": "valuecache",
        "project": "CACHE",
        "flags": [ { "...same FlagRow as /api/v1/overview..." } ]
      }
    ]
  }
  ```
  Ordered by profile name, then strong before weak, then `highlight_order`.

#### `GET /api/v1/papers`
Backs `/research/papers`, sharing the query builder in
`crates/researcher/src/papers.rs` (`AB-575`).

- **Query params**:
  - `title`, `author`: whitespace-separated ASCII case-insensitive `LIKE`
    words, max `MAX_SEARCH = 200` bytes each.
  - `category`: case-insensitive category (primary or cross-list).
  - `since`, `until`: `YYYY-MM-DD` inclusive submission day bounds.
  - `page`: integer `>= 1` (default `1`).
  - `page_size`: integer `1..=100` (default `50`, matching `PAGE_PAPERS`).
  - `include_categories`: `true | false` (default `true`; populates the
    category dropdown via `papers::categories` recursive index seek).
  - `exclude_projects`: omits excluded profiles from `profiles`, `verdicts`,
    `none_profiles`, and `unjudged_profiles`.
- **Response** (`200 OK`, or `503 no_model`):
  ```json
  {
    "api_version": 1,
    "model": "example/model-7b",
    "profiles": [
      { "name": "valuecache", "project": "CACHE", "title": "Value Cache" }
    ],
    "categories": ["cs.AI", "cs.AR", "cs.DB", "cs.DC"],
    "category_matched": true,
    "page": 1,
    "page_size": 50,
    "has_more": true,
    "items": [
      {
        "id": "2612.00001",
        "submitted": "2026-12-16T01:00:00Z",
        "submitted_day": "2026-12-16",
        "title": "Adaptive Eviction for Flash Caches",
        "authors": "A. One, B. Two",
        "abstract_text": "...",
        "primary_category": "cs.OS",
        "other_categories": ["cs.PF"],
        "verdicts": [
          {
            "profile": "valuecache",
            "project": "CACHE",
            "verdict": "strong",
            "summary": "Replaces LRU with a learned admission filter in the slab layer.",
            "task_ref": "CACHE-12"
          }
        ],
        "none_profiles": ["scheduler"],
        "unjudged_profiles": []
      }
    ]
  }
  ```
  Preserves `AB-575`'s decision: `LIKE` without FTS5 and no total match count
  (`LIMIT page_size + 1` for `has_more`). Including `task_ref` on flagged
  verdicts (via a single `IN (paper_ids)` query against `posted`) lets
  `/research/papers` join live task state without extra round trips.

#### `GET /api/v1/papers/{*id}` (introduced in `AB-577`)
Backs `/research/papers/{*id}`. Uses a wildcard suffix (`{*id}` / prefix strip
of `/api/v1/papers/`) because old-style arXiv IDs contain `/` (for example,
`cs/0701001`, documented in `crates/researcher/README.md:198`).

- **Path param**: arXiv ID (strictly validated; rejects `..`, empty, control
  chars, or unexpected characters with `400`). Returns `404 not_found` if no
  row exists in `papers`.
- **Query params**: `exclude_projects`.
- **Response** (`200 OK`, or `404` / `503 no_model`):
  ```json
  {
    "api_version": 1,
    "model": "example/model-7b",
    "paper": {
      "id": "2612.00001",
      "datestamp": "2026-12-16",
      "submitted": "2026-12-16T01:00:00Z",
      "latest_version": "v1",
      "latest_posted": "2026-12-16T01:00:00Z",
      "primary_category": "cs.OS",
      "categories": ["cs.OS", "cs.PF"],
      "title": "Adaptive Eviction for Flash Caches",
      "authors": "A. One, B. Two",
      "abstract_text": "...",
      "comments": "12 pages",
      "license": "http://creativecommons.org/licenses/by/4.0/",
      "deleted": false,
      "harvested_at": "2026-12-16T06:00:00Z"
    },
    "mirror": {
      "versions": [{ "version": 1, "size": 1245000, "fetched_at": "2026-12-16T07:00:00Z" }],
      "text_status": "ok"
    },
    "verdicts": [
      {
        "profile": "valuecache",
        "project": "CACHE",
        "model": "example/model-7b",
        "prompt": "a1b2c3d4e5f60708",
        "is_current_prompt": true,
        "verdict": "strong",
        "matches": ["Eviction policy"],
        "mechanism": "Replaces LRU with a learned admission filter in the slab layer.",
        "reason": "Directly targets flash write amplification under skewed workloads.",
        "secs": 1.84,
        "judged_at": "2026-12-16T03:12:04Z"
      }
    ],
    "posted": [
      {
        "profile": "valuecache",
        "project": "CACHE",
        "task_ref": "CACHE-12",
        "kind": "flag",
        "verdict": "strong",
        "prompt": "a1b2c3d4e5f60708",
        "posted_at": "2026-12-16T03:14:00Z"
      }
    ],
    "feedback": [
      {
        "profile": "valuecache",
        "project": "CACHE",
        "source": "alice/lead",
        "answer": "relevant",
        "reason": "Applies directly to our slab admission policy.",
        "task_ref": "CACHE-12",
        "answered_at": "2026-12-16T10:05:00Z"
      }
    ]
  }
  ```
  Notes:
  - `verdicts` includes current-prompt judgements first (by `model`), followed
    by historical judgements (earlier prompts or other models, with
    `is_current_prompt: false`) so operators can inspect verdict drift after
    profile edits.
  - `feedback.client` (IP address column from the unused web form design) is
    omitted from the JSON contract.

#### `GET /api/v1/digest` (introduced in `AB-577`)
Backs `/research/digest`.

- **Query params**:
  - `date`: `YYYY-MM-DD` (default: newest date present in `digested`; `mode=pending`
    returns flags not yet digested, with `"date": null` and `"digest_date": null`
    on each item — note `digest::pending` at `crates/researcher/src/digest.rs:41-55`
    currently selects `j.reason` but neither `j.mechanism` nor `j.prompt`, so
    `AB-577a` extends or replaces that query to include them).
  - `project`: optional project key or profile name filter.
  - `exclude_projects`.
- **Response** (`200 OK`, or `503 no_model`):
  ```json
  {
    "api_version": 1,
    "model": "example/model-7b",
    "mode": "date",
    "date": "2026-12-16",
    "available_dates": ["2026-12-16", "2026-12-15"],
    "profiles": [
      { "name": "valuecache", "project": "CACHE", "title": "Value Cache" }
    ],
    "items": [
      {
        "paper_id": "2612.00001",
        "title": "Adaptive Eviction for Flash Caches",
        "authors": "A. One, B. Two",
        "submitted_day": "2026-12-16",
        "primary_category": "cs.OS",
        "profile": "valuecache",
        "project": "CACHE",
        "verdict": "strong",
        "current_prompt": true,
        "matches": ["Eviction policy"],
        "mechanism": "...",
        "reason": "...",
        "digest_date": "2026-12-16",
        "task_ref": "CACHE-12",
        "feedback": {
          "answer": "relevant",
          "source": "alice/lead",
          "reason": "...",
          "answered_at": "2026-12-16T10:05:00Z"
        }
      }
    ]
  }
  ```
  Notes:
  - `available_dates` returns up to the 90 most recent distinct `digest` dates
    in `digested` (newest first).
  - Items are ordered confirmed (`relevant`) first, then open/unanswered, then
    rejected (`not-relevant`) last, and within each bucket strong before weak,
    newest submitted first — matching `design-feedback.md` ("Later pages:
    Digest").

#### `GET /api/v1/feedback` (introduced in `AB-577`)
Backs `/research/feedback`.

- **Query params**:
  - `since`, `until`: optional `YYYY-MM-DD` bounds on `answered_at` (and
    `posted_at` for posted counts).
  - `project`: optional project key or profile name filter.
  - `reasons_limit`: integer `1..=200` (default `50`) per profile for
    `not_relevant_reasons`.
  - `exclude_projects`.
- **Response** (`200 OK`):
  ```json
  {
    "api_version": 1,
    "model": "example/model-7b",
    "by_profile": [
      {
        "profile": "valuecache",
        "project": "CACHE",
        "posted_flags": 40,
        "answered_relevant": 12,
        "answered_not_relevant": 18,
        "answered_none": 2,
        "awaiting_feedback": 8,
        "strong_relevant": 6,
        "strong_not_relevant": 2,
        "strong_precision": 0.75,
        "weak_relevant": 6,
        "weak_not_relevant": 16,
        "weak_precision": 0.2727,
        "overall_precision": 0.4,
        "recall_samples_posted": 0,
        "recall_samples_relevant": 0,
        "recall_samples_not_relevant": 0
      }
    ],
    "totals": { "...same numeric fields summed across visible profiles..." },
    "not_relevant_reasons": [
      {
        "profile": "valuecache",
        "project": "CACHE",
        "total": 18,
        "items": [
          {
            "paper_id": "2612.00042",
            "title": "Cluster-Wide Job Placement",
            "verdict": "weak",
            "reason": "Acts at the cluster scheduler, outside this engine.",
            "source": "alice/lead",
            "task_ref": "CACHE-19",
            "answered_at": "2026-12-16T09:00:00Z"
          }
        ]
      }
    ]
  }
  ```
  Notes:
  - Precision is `relevant / (relevant + not_relevant)` (excluding `none`,
    consistent with `match labels --from-feedback`), and `null` when the
    denominator is 0.
  - `posted_flags` and `strong_*`/`weak_*` join `feedback` to `posted`
    (`kind = 'flag'`) and use the pair's latest non-`none` answer (matching
    `match labels --from-feedback`). `autobahn-server` also joins live open
    `research-flag` task counts from its own database (Section 3.2).

### 2.4 `researcher serve` HTTP server: `tiny_http` vs `axum`

- **Decision: keep `tiny_http` for the read-only `/api/v1/*` endpoints, with
  targeted concurrency and query-timeout hardening.**
  - Every other subcommand in `crates/researcher` is synchronous blocking Rust
    over `rusqlite`. Migrating `serve` to `axum` + `tokio` would add an async
    runtime solely for read-only endpoints whose SQLite queries still must run
    on blocking OS threads (`spawn_blocking` + a connection pool).
  - **Hardening required on `tiny_http` in Phase 1**:
    1. **Concurrency isolation**: today `SERVE_THREADS = 4` means 4 concurrent
       `LIKE` scans on `/api/v1/papers` (measured at 1.38 s each in
       `crates/researcher/README.md:904`) or `/?weeks=156` (up to 6.4 s) fill
       every worker thread and stall `/stream` and `/api/v1/health`. Raise
       `SERVE_THREADS` to `8` and gate heavy portal/API queries behind an
       atomic in-flight counter / semaphore capped at `4` (returning `503 busy`
       with `Retry-After: 1` immediately when saturated) so at least 4 threads
       remain available for `/stream` and `/api/v1/health`.
    2. **SQLite query deadline via `progress_handler` (panic-safe)**: enable
       the `"hooks"` feature on `rusqlite` in `crates/researcher/Cargo.toml`
       (`features = ["bundled", "hooks"]`; `Connection::progress_handler` is
       `#[cfg(feature = "hooks")]` and takes `&mut self`), change
       `stream::respond` (or a thin worker-loop wrapper around it) to accept
       `&mut Db`, and attach a per-request `progress_handler` (invoked every
       ~10,000 VM ops) checking `Instant::now() >= deadline` and returning
       `true` to raise `SQLITE_INTERRUPT`. Because `stream.rs:310-316` wraps
       `respond` in `std::panic::catch_unwind` and reuses the worker thread's
       `Connection`, clear the handler (`progress_handler(0, None::<fn() -> bool>)`)
       and restore `busy_timeout(30 s)` **unconditionally after `catch_unwind`
       returns** (outside the panic boundary, or via a `Drop` guard on `&mut Db`)
       so a panic never leaves a stale deadline poisoning subsequent `/stream`
       or API requests on that thread. Set deadlines slightly shorter than
       `autobahn-server`'s client timeout (`9 s` for `/api/v1/overview` and
       `/api/v1/papers`, `4.5 s` for `/api/v1/day/*`, `/api/v1/papers/*`,
       `/api/v1/runs`, `/api/v1/digest`, `/api/v1/feedback`; no short deadline
       on `/stream`), mapping `ErrorCode::OperationInterrupted` to
       `504 timeout`. This prevents a slow query from burning CPU/disk after
       `autobahn-server` has timed out.
    3. **Shorter `busy_timeout` for API threads**: keep 30 s for `/stream`,
       dropping to 5 s for API queries and restoring to 30 s unconditionally
       after `catch_unwind` returns so a blocked WAL checkpoint surfaces
       `503 busy` before `autobahn-server`'s HTTP timeout.
- **Reopen condition for migrating `researcher serve` to `axum`**: migrate when
  `AB-565` (write API) introduces authenticated write endpoints, body size
  limits, Tower middleware, or streaming/SSE needs where `tiny_http`'s
  synchronous request model becomes limiting.

---

## 3. Svelte routes and `.json` endpoints in `autobahn-server`

### 3.1 Configuration and route table

`autobahn-server serve` (`crates/autobahn-server/src/main.rs`) adds one
optional flag:

- `--researcher-url <URL>` (env `AUTOBAHN_RESEARCHER_URL`, default unset).
- `--researcher-token-file <PATH>` (env `AUTOBAHN_RESEARCHER_TOKEN_FILE`,
  default unset; AB-6235): the bearer token sent to that researcher, read at
  start as the OIDC client secret is (mode 0600, one value).

`api::Config` (`crates/autobahn-server/src/api.rs`) carries
`pub researcher_url: Option<String>`. `crates/autobahn-server/Cargo.toml` moves
`reqwest` from `[dev-dependencies]` to `[dependencies]` (`default-features =
false`, `features = ["json", "query", "rustls"]` matching workspace
`reqwest 0.13.5`, where `RequestBuilder::query` requires the `"query"` feature),
and adds `ca-certificates` to `[package.metadata.deb] depends` so `https://`
`--researcher-url` targets verify cleanly on minimal Debian hosts.

When `researcher_url` is `Some(_)`, `web::router` (`crates/autobahn-server/src/web/mod.rs`)
mounts these read-only GET/HEAD routes inside the existing `api::host_allowed` +
CSP middleware:

| HTML route | Matching `.json` endpoint | Vite shell (`web/*.html`) | Svelte component | Upstream `researcher` call(s) |
| --- | --- | --- | --- | --- |
| `/research` | `/research.json` | `research.html` | `Research.svelte` | `GET /api/v1/overview` + parallel `GET /api/v1/runs` |
| `/research/day/{date}` | `/research/day.json/{date}` | `research-day.html` | `ResearchDay.svelte` | `GET /api/v1/day/{date}` |
| `/research/papers` | `/research/papers.json` | `research-papers.html` | `ResearchPapers.svelte` | `GET /api/v1/papers` |
| `/research/papers/{*id}` | `/research/papers.json/{*id}` | `research-paper.html` | `ResearchPaper.svelte` | `GET /api/v1/papers/{*id}` |
| `/research/digest` | `/research/digest.json` | `research-digest.html` | `ResearchDigest.svelte` | `GET /api/v1/digest` |
| `/research/feedback` | `/research/feedback.json` | `research-feedback.html` | `ResearchFeedback.svelte` | `GET /api/v1/feedback` |

Design details:

- **One builder per page (`app.rs` rule) with split HTML/JSON error responses**:
  every HTML route and its `.json` sibling call the same
  `async fn research_*_data(svc, ui, ...) -> Result<..., ResearchError>`
  builder. HTML handlers wrap `Ok(data)` with `app::shell` and render
  `Err(e)` via `ErrorPage` (carrying `research_enabled: true` and HTTP status
  `400`/`404`/`501`/`502`/`503`/`504`); `.json` handlers wrap `Ok(data)` with
  `usage::json_response` and render `Err(e)` as `application/json`
  `{ "error": "..." }` with the same status (not via `WebError`, whose
  `IntoResponse` at `web/mod.rs:224-260` unconditionally renders HTML). All
  view structs derive `#[cfg_attr(test, derive(ts_rs::TS))]`, are registered in
  `app::tests::bindings()`, and compile into `web/src/lib/types/api.ts`.
- **Route syntax (`matchit 0.8` + wildcard paper IDs)**: Axum 0.8's `matchit`
  router forbids static suffixes after a path parameter (`/{date}.json` panics
  at startup with `InvalidParamSegment`), so `.json` sits on the static
  segment: `/research/day.json/{date}`, `/research/papers/{*id}`, and
  `/research/papers.json/{*id}` — matching `/d/{project}/{*path}` and
  `/d.json/{project}/{*path}` (`crates/autobahn-server/src/web/mod.rs:162-164`).
  The wildcard `{*id}` also handles old-style arXiv IDs containing `/`
  (`cs/0701001`) and new-style IDs containing `.` (`2612.00001`) cleanly
  without `%2F` issues or `.json` suffix collisions.
- **When `--researcher-url` is unset**: `/research*` routes are **not**
  registered in `web::router`. Requests to `/research` hit `api::router`'s
  authenticated fallback (`401` without a bearer token, `404` with one),
  preserving `api.rs:95-98`'s guarantee that unauthenticated callers cannot
  probe unmounted paths.
- **Shared heatmap and theme**: generalize `web/src/lib/heatmap.ts`'s `grid()`
  (or add a generic `dayGrid` helper) so `Research.svelte` draws both
  `papers` and `flags` calendar heatmaps with the same 10 px grid, `--heat-0..4`
  dark/light variables from `web/src/theme.css`, and `<a href="/research/day/{day}">`
  cell links.
- **Sub-navigation**: `/research/*` pages render a compact sub-nav bar inside
  `<main>` (`Overview`, `Papers`, `Digest`, `Feedback`), keeping the global
  `<header>` to a single `Research` tab.

### 3.2 Live `autobahn` task and inbox state join

`researcher.db` only updates `feedback` hourly (`researcher-feedback.timer`)
and stores the `task_ref` returned when `create_task` ran. Because
`autobahn-server` owns `autobahn.db`, every `/research/*` handler joins live
task and inbox state in-process without N+1 queries:

1. **Batch task lookup (`Service::task_states_by_refs`)**:
   - Add one read-only method in `crates/autobahn-server/src/service/tasks.rs`:
     ```rust
     pub async fn task_states_by_refs(
         &self,
         actor: &Actor,
         refs: &[String],
     ) -> Result<HashMap<String, LiveTaskStatus>>
     ```
   - Collect all distinct `Some(task_ref)` values on the current page (at most
     `PAGE_ROWS = 200` on `/research`, `50` on `/research/papers`, typically
     fewer on `/research/day/{date}` and `/research/digest`).
   - Parse each `KEY-N` into `(key.to_ascii_uppercase(), number)` (skipping
     malformed strings) and resolve in **one batched SQLite query per chunk of
     200 refs** using the exact alias resolution rules of `find_task`
     (`crates/autobahn-server/src/service/tasks.rs:198-227`):
     - First match `task_ref_aliases (key, number) -> task_id` (tasks moved by
       `project-merge`, migration `0021_project_merge.sql`).
     - Otherwise match `(projects.key = key OR project_key_aliases (key,
       merged = 0))` + `tasks.number = number` (current keys and `project-rename`
       aliases).
     - Join `projects` to obtain the canonical `reference` (`p.key || '-' ||
       t.number`), canonical `project` (`p.key`), `project_status` (`p.status`),
       `tasks.state`, `tasks.proposed`, `tasks.priority`, and `tasks.updated_at`.
   - For the resolved `task_id`s, run one second `IN (...)` query over `events`
     (indexed by `events_task`) and `task_labels` to determine the latest
     `task_accepted` / `task_updated (declined: true)` event and
     `relevant`/`not-relevant` labels.
   - Total overhead per page: **at most 2 SQLite queries**, never N+1.
2. **Derived `LiveTaskStatus` (in `autobahn-server`)**:
   - `triage`:
     - `proposed`: `task.proposed && !matches!(task.state, Done | Canceled)` —
       waiting in the project's inbox; links to `/t/{canonical_ref}` and the
       project's inbox `/p/{project}?proposed=true`.
     - `accepted`: `task_accepted` event (or non-proposed task labelled
       `relevant` and not also labelled `not-relevant`), alongside its live
       workflow `state` (`backlog`, `ready`, `in_progress`, `review`,
       `blocked`, `done`, or `canceled` if a previously accepted task was
       later canceled).
     - `declined`: `task_updated` with `declined: true`, or `proposed &&
       state == Canceled`, or `done` labelled `not-relevant` (and not also
       labelled `relevant`).
     - `open`: open non-proposed task with no accept/decline signal (e.g.
       posted before the actor was held via `AB-551`).
     - `closed`: `done` or `canceled` with no unambiguous relevant/not-relevant
       signal (including a legacy `done` task carrying both `relevant` and
       `not-relevant` labels, matching `post::answer` at
       `crates/researcher/src/post.rs:1118-1125`).
   - `canonical_ref`: always displayed and linked as `/t/{canonical_ref}` even
     if `researcher.db` still holds a pre-rename or pre-merge ref.
   - **Missing tasks**: if `task_ref` is absent from `autobahn.db` (e.g.,
     `researcher` posted to another autobahn instance or DB was restored),
     `live_task` is `status: "missing"` and renders as plain text with a
     `missing` badge rather than a broken link.
   - **Archived/inactive projects**: tasks in `paused` or `done` projects stay
     visible and linked (matching `/` in `crates/autobahn-server/src/web/mod.rs:620-622`), carrying
     `project_status` for context.
   - **Excluded projects**: if a resolved task's canonical `project` is in
     `Hidden`, the entire flag/posted/feedback row is dropped before
     serialization (Section 4.1).
3. **Live open-flag counts join**:
   - `/research/feedback` (and optionally the profile summary on `/research`)
     calls the existing `Service::open_flags_by_project(&v)`
     (`crates/autobahn-server/src/service/projects.rs:551`), filtered by
     `!hidden.has(&project)`.
   - Each project row displays its live open `research-flag` inbox count
     (linking directly to `/p/{project}?proposed=true`) next to `researcher`'s
     recorded precision statistics, eliminating the 1-hour `match feedback`
     lag.

### 3.3 Navigation bar integration

- `web/src/lib/Layout.svelte` renders `{#if showResearch}<a href="/research">Research</a>{/if}`
  between `Usage` and `<span class="muted">read-only</span>`.
- To avoid adding an unrelated `research_enabled` field to every existing
  `.json` endpoint (`/overview.json`, `/inbox.json`, `/activity.json`,
  `/usage.json`, `/p/{key}/about.json`, `/d.json/{project}/{*path}`),
  `app::shell` accepts a `research_enabled: bool` flag (from `Ui`) and, when
  `true`, emits a second static JSON data block right after `#autobahn-data`:
  ```html
  <script type="application/json" id="autobahn-ui">{"research":true}</script>
  ```
  - Valid HTML5 inside `<body>`, ignored by CSP `script-src 'self'` (same
    mechanism as `#autobahn-data`), requires no change to committed
    `web/*.html` templates or `web/test/dist.test.ts`.
  - `web/src/lib/data.ts` exports `uiConfig(doc = document)` defaulting to
    `{ research: false }` when `#autobahn-ui` is absent, so existing vitest
    tests pass unchanged.
- For the remaining Askama template `crates/autobahn-server/templates/web/base.html`
  (used by `TaskPage` and `ErrorPage`), add `research_enabled: bool` to both
  structs (threading `research_enabled` into `WebError` / `ResearchError` so
  `ErrorPage` knows whether to show the tab) and conditionally render
  `<a href="/research">Research</a>` in `base.html` so clicking from
  `/research` into `/t/{ref}` or hitting an error page does not hide the
  `Research` tab. (Removed automatically when `/t/{ref}` is ported to Svelte.)

### 3.4 CSP compatibility

`crates/autobahn-server/src/web/mod.rs:44-45` sets:

```
default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'
```

**No CSP relaxation is required:**

- **No `connect-src` / no client-side `fetch`**: all `/research/*` pages embed
  their server-fetched data in `#autobahn-data`, exactly like `/`, `/inbox`,
  `/project`, and `/usage`.
- **`form-action 'none'` preserved**: browsers block even `<form method="get">`
  submissions under `form-action 'none'`. Because every Svelte page already
  requires JavaScript (`<noscript>This page needs JavaScript.</noscript>`),
  filter/search bars on `/research`, `/research/papers`, and `/research/digest`
  use `<form onsubmit={handleSubmit}>` that calls `event.preventDefault()`,
  encodes non-empty fields via `URLSearchParams` (resetting `page` to 1), and
  navigates with `window.location.assign("/research/papers?" + params)`. This
  preserves Enter-to-submit keyboard behaviour without triggering native form
  submission, keeping `form-action 'none'` (and its test assertions in
  `crates/autobahn-server/tests/web.rs`) untouched.
- **Plain `<a href>` links** for sort headers, pagination (`Previous`/`Next`),
  heatmap day links (`/research/day/{date}`), digest date links, task links
  (`/t/{ref}`), project inbox links (`/p/{key}?proposed=true`), and `Clear`.
- **External arXiv links**: constructed in Rust as
  `https://arxiv.org/abs/{validated_id}` (never passing through arbitrary URLs
  from upstream), rendered as `<a href={...} rel="noopener noreferrer">`
  (paired with the server's `Referrer-Policy: no-referrer`).
- **Zero `{@html}`**: all titles, authors, abstracts, mechanism sentences,
  reasons, and profile names render through Svelte text interpolation, which
  auto-escapes HTML and keeps eslint's `svelte/no-at-html-tags` clean.
- **Auto-refresh**: unlike standalone `researcher serve`'s 30-second
  `<meta http-equiv=refresh>`, `/research/*` pages do not auto-reload
  (consistent with the rest of `autobahn-server`'s web UI, avoiding scroll
  jumps and repeated 1-second SQLite scans from idle tabs). Pages show the
  upstream `generated_at` timestamp and a plain `<a href="...">Refresh</a>`
  link.

---

## 4. Auth, visibility, SSRF, and degradation

### 4.1 Auth and `--ui-exclude-project` visibility

- **Auth model**: identical to existing `autobahn-server` UI pages — no login,
  outside bearer-token auth, protected against browser DNS rebinding by
  `api::host_allowed` (`403` on disallowed/missing `Host`), read-only (`GET` /
  `HEAD` only, `405` otherwise), using `viewer()`. Any network client able to
  reach `autobahn-server`'s listen port can view `/research/*`.
- **`--ui-exclude-project` enforcement (two layers)**:
  1. **Full alias expansion & upstream filtering**: extend `Hidden::load`
     (`crates/autobahn-server/src/web/mod.rs:268-311`) via a `Service` helper
     to also collect every `project_key_aliases.key` row belonging to each
     hidden project ID (both `merged = 0` rename aliases and `merged = 1`
     merge aliases, including former rename aliases of projects merged into a
     hidden project — closing the gap where `svc.keys_merged_into` alone misses
     `OLD -> SECRET` renames). `autobahn-server` passes this complete sorted
     key set as `exclude_projects=...` to `researcher`. `researcher` excludes
     matching profiles before computing totals, daily flag/judged counts,
     activity counts, filter dropdowns, pagination, verdicts, `none_profiles`,
     `unjudged_profiles`, digest rows, and feedback stats — and scopes
     historical tables (`/api/v1/papers/{*id}`, `/api/v1/digest`,
     `/api/v1/feedback`) to currently loaded visible profiles so removed or
     renamed hidden profiles cannot leak historical rows.
  2. **Query-parameter rejection**: if a request passes `?project=SECRET` (or
     a former/merged alias of `SECRET`) on `/research`, `/research/digest`, or
     `/research/feedback`, `autobahn-server` checks `hidden.has(&normalized)`
     before upstream lookup and returns the **identical** `400 Bad Request`
     status and message format as upstream returns for a nonexistent project
     key, preventing existence probing.
  3. **Defense-in-depth post-filtering**: after joining `task_ref`s via
     `Service::task_states_by_refs`, `autobahn-server` drops any row whose
     resolved canonical project **or** upstream `project` field is in `Hidden`.
     This closes the gap if an older `researcher` ignores `exclude_projects` or
     a project was renamed/merged after `researcher` recorded `task_ref`.
- **Multi-profile and unmapped profiles**:
  - Profiles in `researcher` with `autobahn = None` map to no autobahn project,
    so `--ui-exclude-project` (which lists autobahn project keys) leaves them
    visible, labelled by profile name with no project link.
  - As established in `crates/researcher/docs/design-feedback.md`
    ("Deployment"), profiles belonging to a separate engagement or private
    workflow belong in a separate consumer `researcher` instance rather than on
    the shared server. If an operator ever needs to hide an unmapped profile
    without a second instance, an additive `--researcher-exclude-profile` flag
    can be added later with no API breaking change.
  - Raw arXiv paper metadata (`/research/papers` rows, `papers` counts) is
    public CC0 data independent of projects and is not hidden; only verdicts,
    flags, and task links for excluded projects are stripped.

### 4.2 SSRF and URL validation on `--researcher-url`

- **Startup validation (`serve_config` in `crates/autobahn-server/src/main.rs`)**:
  invalid `--researcher-url` / `AUTOBAHN_RESEARCHER_URL` stops
  `autobahn-server serve` from starting:
  - Must parse as an absolute URL with scheme `http` or `https`.
  - Must have a host and **no** userinfo (`user:pass@`), query (`?`), or
    fragment (`#`).
  - Path must be empty or `/` (normalized by stripping trailing `/`).
  - Reject link-local / cloud metadata IPs (`169.254.0.0/16`, `fe80::/10`,
    `fd00:ec2::254`, IPv4-mapped IPv6 equivalents such as `::ffff:169.254.0.0/112`
    via `v6.to_ipv4_mapped()`) and unspecified addresses (`0.0.0.0`, `::`).
  - Log a startup `tracing::warn!` if the scheme is `http` and the host is not
    loopback (`localhost`, `127.0.0.1`, `::1`).
- **Per-request defenses (`ResearchClient`)**:
  - Built once at startup with `reqwest::redirect::Policy::none()`: any `3xx`
    response from `researcher` is treated as `502 Bad Gateway`, never followed.
  - **No raw path or query passthrough**: `autobahn-server` never concatenates
    an incoming path or raw query string onto `researcher_url`. Every upstream
    request is built from the validated base URL + a fixed `/api/v1/...` route
    template + parsed, typed, validated parameters:
    - `{date}` parsed as `chrono::NaiveDate` (`1000..=9999`) and formatted as
      `%Y-%m-%d`.
    - `{*id}` validated strictly against unversioned arXiv ID syntax matching
      `profile::is_arxiv_id` (`crates/researcher/src/profile.rs:245-262`,
      without any `vN` version suffix since `papers.id` is unversioned): either
      new-style `YYMM.NNNN[N]` (4 digits, `.`, 4–5 digits) or old-style
      `<archive>/NNNNNNN` (`[a-z-]+`, `/`, 7 digits; optionally
      `<archive>.<SUB>/NNNNNNN`), rejecting `..`, `%`, `?`, `#`, whitespace,
      control characters, and leading/trailing `/`.
    - Query parameters serialized through `reqwest::RequestBuilder::query`.
  - **Response body cap**: cap upstream responses at `16 MiB` (checking
    `content_length()` and streaming into a bounded buffer) so a misbehaving
    upstream cannot OOM `autobahn-server`.

### 4.3 Timeouts, HTTP error mapping, and degraded rendering

- **Timeouts**:
  - `connect_timeout`: `2 s` (loopback/LAN fails immediately if `researcher
    serve` is stopped).
  - Overall request timeout: `10 s` for `/api/v1/overview` and
    `/api/v1/papers` (covering measured 0.7–6.4 s heavy queries on 1.08M
    papers); `5 s` for `/api/v1/day/{date}`, `/api/v1/papers/{*id}`,
    `/api/v1/runs`, `/api/v1/digest`, `/api/v1/feedback`, `/api/v1/health`.
  - Paired with `researcher`'s SQLite `progress_handler` deadlines (`9 s` /
    `4.5 s`), so `researcher` cancels queries cleanly before `autobahn-server`
    drops the socket.
- **Error mapping and degradation**:

| Condition | HTML route (`/research*`) | `.json` route (`/research*.json`) |
| --- | --- | --- |
| `--researcher-url` unset | Route unmounted (`401` unauth / `404` auth); `Research` nav tab hidden | Same |
| `researcher serve` down (refused / reset / DNS) | `503 Service Unavailable` error page (with working nav bar to all other `autobahn` pages) | `503` JSON `{ "error": "..." }` |
| `researcher` timeout or `504` | `504 Gateway Timeout` suggesting a narrower filter/date range | `504` JSON `{ "error": "..." }` |
| `researcher` `503` (`no_model` or `busy`) | `503 Service Unavailable` forwarding the actionable message | `503` JSON `{ "error": "..." }` |
| `researcher` `400` (`bad_request`) | `400 Bad Request` with validation message | `400` JSON `{ "error": "..." }` |
| `researcher` `404` with `code: "not_found"` on primary resource (e.g. unknown paper ID) | `404 Not Found` | `404` JSON `{ "error": "..." }` |
| `researcher` `404` (`code: "unknown_route"` or non-JSON `404` from pre-P1 `researcher`) on **optional sub-endpoint** (`/api/v1/runs` called from `/research`) | **`200 OK` partial render**: overview/heatmaps/flags render normally with `runs: null` and a muted note ("Run status requires a newer `researcher serve`") | `200 OK` with `runs: null`, `runs_note: "..."` |
| `researcher` `404` (`code: "unknown_route"` or non-JSON `404` from older `researcher`) on standalone page (`/research/digest`, `/research/feedback`, `/research/papers/{*id}`) | `501 Not Implemented` stating that this view requires a newer `researcher serve` | `501` JSON `{ "error": "..." }` |
| `researcher` `500`, `3xx`, invalid JSON, or `>16 MiB` body | `502 Bad Gateway` (details logged via `tracing::warn!`, generic message shown) | `502` JSON `{ "error": "..." }` |

- **Fault isolation**: no existing `autobahn-server` handler (`/`, `/inbox`,
  `/activity`, `/usage`, `/p/*`, `/t/*`, `/d/*`, `/mcp`, `/api/*`, `/metrics`)
  ever calls `researcher`. A hung or stopped `researcher serve` has zero impact
  on the rest of `autobahn-server`.

---

## 5. Disposition of standalone `researcher serve` HTML pages

- **Decision: keep existing HTML pages (`/`, `/days`, `/day/<date>`,
  `/papers`) as a minimal, frozen fallback; build no new HTML in `researcher
  serve`.**
  - **Why keep**: consumer instances (workstation/laptop installs pulling
    `/stream` with their own `profiles/` and no `autobahn-server`,
    `crates/researcher/docs/design-feedback.md` "Deployment") and direct
    operator debugging when `autobahn-server` is stopped still benefit from
    zero-dependency browsing on `http://127.0.0.1:8095/`.
  - **Zero duplicated query logic**: Phase 1 refactors `portal.rs` and
    `papers.rs` so the SQL queries and filtering/sorting return structured data
    structs consumed by both the existing HTML renderers and `/api/v1/*` JSON
    handlers. Keeping the frozen HTML views costs only thin formatting code.
  - **No new HTML in `researcher serve`**: `AB-576`'s Runs/Mirror UI and
    `AB-577`'s Paper detail, Digest, and Feedback/precision UI are implemented
    **only** in `autobahn-server`'s Svelte app. No web feedback form is built
    in either binary.
  - **Scope of `/stream` and `AB-565` write API**:
    - `GET /stream` remains strictly on `researcher serve` (never proxied by
      `autobahn-server`; consumer instances continue pulling directly from
      `researcher serve`).
    - The planned `AB-565` write API remains strictly on `researcher serve`
      (which owns `researcher.db` and `profiles-repo` on disk).
      `autobahn-server`'s web UI stays strictly read-only (`GET`/`HEAD`).
  - **Reopen condition for deleting standalone HTML from `researcher serve`**:
    reopen if consumer instances no longer browse `researcher serve` directly
    (or run alongside `autobahn-server`) and maintaining the frozen HTML
    renderers in `portal.rs` / `papers.rs` causes friction.

---

## 6. Implementation plan and impact on `AB-576` and `AB-577`

Each task below is scoped to a single reviewable PR in dependency order. (The
lead files the new tasks and updates `AB-576` and `AB-577`.)

### Dependency order

```
P1 (researcher JSON API v1: health, overview, day, papers)
 ├──► P2a (autobahn-server client, --researcher-url, batch task join, /research + /research/day)
 │     ├──► P2b (autobahn-server /research/papers Svelte page) ──┐
 │     └──► AB-576 (runs table + /api/v1/runs + Runs/Mirror)    │
 └──► AB-577a (researcher /api/v1/papers/{*id}, digest, feedback)├──► AB-577b (autobahn-server paper detail, digest, feedback)
                                                                │     (depends on AB-577a, P2a, and P2b)
```

### Task breakdown

1. **New task P1 — `researcher serve`: read-only JSON API v1 (`/api/v1/health`, `/api/v1/overview`, `/api/v1/day/{date}`, `/api/v1/papers`)**
   - Extract structured data builders from `crates/researcher/src/portal.rs`
     and `crates/researcher/src/papers.rs` so existing standalone HTML and the
     new JSON endpoints share one query/filter/sort layer.
   - Add `crates/researcher/src/api.rs` and route `/api/v1/health`,
     `/api/v1/overview`, `/api/v1/day/{date}`, and `/api/v1/papers` in
     `stream::respond` (returning `api_version: 1`, standard error envelope
     including distinct `not_found` vs `unknown_route`, nullable `project`,
     `exclude_projects` filtering before counts/pagination/activity including
     `none_profiles`, and `task_ref` on flagged paper verdicts).
   - Harden `stream::Server`: enable `rusqlite` `features = ["bundled", "hooks"]`,
     raise `SERVE_THREADS` to `8` with a 4-slot cap on heavy portal/API queries
     (leaving threads free for `/stream` and `/api/v1/health`), and enforce
     panic-safe SQLite `progress_handler` deadlines (`9 s` / `4.5 s` ->
     `504 timeout`) and 5 s API `busy_timeout`, unconditionally clearing the
     handler and restoring `busy_timeout(30 s)` after `catch_unwind` returns.
   - Tests: unit + HTTP integration tests covering every query parameter,
     `exclude_projects`, `NoModel` `503`, `400`/`unknown_route` errors,
     `progress_handler` interruption + post-panic thread reuse, and
     non-regression of `/`, `/day/<date>`, `/papers`, and `/stream`.

2. **New task P2a — `autobahn-server`: `--researcher-url`, `ResearchClient`, batch task join, `Research` nav tab, and `/research` + `/research/day/{date}` Svelte pages**
   - Move `reqwest` to `[dependencies]` in `crates/autobahn-server/Cargo.toml`
     with `features = ["json", "query", "rustls"]` and add `ca-certificates` to
     `[package.metadata.deb] depends`.
   - Add `--researcher-url` / `AUTOBAHN_RESEARCHER_URL` with startup URL/SSRF
     validation (`main.rs`, `api::Config`).
   - Extend `Hidden::load` to include all `project_key_aliases` rename and
     merge aliases for every hidden project ID, and add
     `Service::task_states_by_refs` in
     `crates/autobahn-server/src/service/tasks.rs` (batched, alias-aware for
     `project-rename` and `project-merge`, returning canonical refs and live
     triage state).
   - Add `#autobahn-ui` nav metadata in `app::shell` + `uiConfig()` in
     `web/src/lib/data.ts` + conditional `Research` tab in `Layout.svelte` and
     `templates/web/base.html` (threading `research_enabled` into `WebError` /
     `ResearchError`).
   - Generalize `web/src/lib/heatmap.ts` so `Research.svelte` reuses the theme
     calendar SVG with day links.
   - Implement `/research`, `/research.json`, `/research/day/{date}`,
     `/research/day.json/{date}` (`Research.svelte`, `ResearchDay.svelte`,
     `ResearchError` HTML vs JSON error responses, `ts-rs` bindings, rebuilt
     `web-dist/`), using CSP-safe `onsubmit` + `window.location.assign`
     (`form-action 'none'` unchanged).
   - Tests: router tests in `crates/autobahn-server/tests/` (mounted vs
     unmounted, `Host` `403`, `405`, CSP unchanged, `--ui-exclude-project`
     including renamed/merged aliases and existence-probing parity, upstream
     down `503`/timeout `504`/bad JSON `502`/redirect `502` on both HTML and
     `.json`), vitest component + `dist.test.ts` tests, and a cross-crate
     contract test in `crates/researcher/tests/` against an in-process
     `researcher::stream::Server` (plus missing-optional-field and
     unknown-extra-field fixture tests).

3. **New task P2b — `autobahn-server`: `/research/papers` Svelte page**
   - Implement `/research/papers` and `/research/papers.json`
     (`web/research-papers.html`, `ResearchPapers.svelte`), joining live task
     state for flagged verdicts via `Service::task_states_by_refs` and
     enforcing `exclude_projects` + defense-in-depth post-filtering.
   - Search/filter form (`title`, `author`, `category`, `since`, `until`) via
     CSP-safe `onsubmit` + `URLSearchParams`; pagination via plain `<a href>`.
   - Router tests, vitest tests, and `scripts/ci-web.sh`.

4. **Updated scope for `AB-576` — `runs` table, fast mirror summary, `/api/v1/runs`, and Runs/Mirror section on `/research`**
   - **Already built (do NOT duplicate)**: judge activity "now" line, 7d/30d/all-time
     totals, papers and flags calendar heatmaps, harvest final/pending state,
     sortable/filterable flag table, and `/day/<date>` (all exist in
     `crates/researcher/src/portal.rs`).
   - **Remaining scope for `AB-576`**:
     1. Bump `SCHEMA_VERSION` to `12` in `crates/researcher/src/db.rs` adding
        an additive `runs (id INTEGER PRIMARY KEY, kind TEXT NOT NULL,
        started_at TEXT NOT NULL, finished_at TEXT, updated_at TEXT NOT NULL,
        done INTEGER, total INTEGER, url TEXT, status TEXT NOT NULL)` table (no
        `ALTER` of existing tables).
     2. Instrument `judge::run_judge` (`crates/researcher/src/judge.rs`) to
        insert a `kind = 'judge'` row on start (stripping any userinfo from
        `url`), update `done`/`updated_at` every 100 pairs, and record
        `finished_at`/`status` on exit.
     3. Add `researcher run start|finish` subcommand and wire
        `crates/researcher/scripts/daily.sh` (and `mirror index`/`mirror fetch`)
        to record `daily` and `mirror` run rows (with `mirror` recording
        `wanted` count in `total` and `fetched` in `done`).
     4. Add `GET /api/v1/runs` in `researcher serve` (advertised in
        `/api/v1/health` `capabilities`), treating unfinished rows with stale
        `updated_at` as abandoned rather than `current`, stripping any
        userinfo from `url`, and computing mirror counts via fast aggregates
        on `pdfs`/`texts` + latest `mirror` run row (never calling
        `mirror::wanted` per request).
     5. Wire `autobahn-server`'s `/research` + `/research.json` to fetch
        `/api/v1/runs` in parallel with `/api/v1/overview` (degrading cleanly
        to `runs: null` on `404` from older `researcher`) and render the Runs &
        Mirror status section in `Research.svelte`. No new standalone HTML in
        `researcher serve`.

5. **Updated scope for `AB-577` — Paper detail, Digest, and Feedback/precision views (split into `AB-577a` + `AB-577b`)**
   - **Dropped from `AB-577`**: the unauthenticated web feedback form in
     `researcher serve` (`source = 'web'`, opening `researcher.db` read-write
     in `serve`, storing client IP). Flag triage stays in `autobahn`'s
     proposed-task inbox (`AB-566` + `AB-551`) with authenticated actor
     identity; the UI links directly to `/t/{ref}` and `/p/{key}?proposed=true`.
   - **`AB-577a` (`researcher` JSON endpoints)**:
     - Implement `GET /api/v1/papers/{*id}` (supporting old-style `cs/0701001`
       IDs, current + historical verdicts, `posted`, `feedback` without
       `client`, mirror/text status), `GET /api/v1/digest` (date selection +
       `available_dates` + `mode=pending`, confirmed-first ordering), and
       `GET /api/v1/feedback` (per-profile strong/weak/overall precision
       excluding `none`, recall samples, capped `not-relevant` reasons).
     - Advertise `paper_detail`, `digest`, `feedback` in `/api/v1/health`.
     - Unit and HTTP tests including `exclude_projects` and old-style arXiv IDs.
   - **`AB-577b` (`autobahn-server` Svelte views; depends on `AB-577a`, `P2a`, and `P2b`)**:
     - Implement `/research/papers/{*id}` (`ResearchPaper.svelte`),
       `/research/digest` (`ResearchDigest.svelte`), and `/research/feedback`
       (`ResearchFeedback.svelte`) plus their `.json` siblings.
     - Link paper titles across `/research`, `/research/day/{date}`,
       `/research/papers`, and `/research/digest` to `/research/papers/{id}`
       (keeping the external arXiv link beside it).
     - Join live task status (`Service::task_states_by_refs`) on Paper detail
       and Digest, and live open `research-flag` counts
       (`Service::open_flags_by_project`) on Feedback, linking directly to
       `/t/{ref}` and `/p/{key}?proposed=true`.
     - Router tests, contract tests, vitest tests, and `scripts/ci-web.sh`.

6. **Operational follow-up (after P1 + P2a release)**
   - Set `AUTOBAHN_RESEARCHER_URL=http://127.0.0.1:8095` (or the host's
     configured `researcher serve` URL) in `/etc/autobahn/server.env` and
     restart `autobahn-server.service`. Document the flag in
     `crates/autobahn-server` and `crates/researcher` READMEs.

---

## 7. Alternatives ruled out

- **Option A — `autobahn-server` reads `researcher.db` and `profiles-repo`
  directly**: ruled out by owner decision (2026-12-16). Couples
  `autobahn-server` to `researcher.db`'s schema version (`SCHEMA_VERSION` bumps
  like v12 `runs`), migration cadence, 1M-row SQLite page cache, and
  `profiles-repo` on disk, and requires co-locating both services on the same
  host and filesystem. Reopen only if loopback HTTP latency ever becomes a
  measured bottleneck (unlikely given 0.7–6.4 s SQLite query times dominate
  sub-millisecond loopback JSON serialization).
- **Sharing `/api/v1/*` wire structs in `autobahn-types`**: ruled out because
  `researcher` and `autobahn-server` ship on independent release schedules and
  separate `.deb` packages; local structs with `#[serde(default)]` plus a
  workspace contract test enforce genuine mixed-version compatibility. Reopen
  if a third consumer needs the exact same wire types and drift recurs.
- **Migrating `researcher serve` from `tiny_http` to `axum` now**: ruled out
  for read-only v1 because all `researcher` SQLite work is synchronous
  `rusqlite` and `tiny_http` with a concurrency cap + `rusqlite`'s `hooks`
  feature (`progress_handler`, panic-safely cleared after `catch_unwind`)
  solves the blocking/timeout problem with zero new crate dependencies. Reopen
  when `AB-565` (write API) needs async middleware, body limits, or streaming.
- **Relaxing `form-action 'none'` in `autobahn-server`'s CSP**: ruled out
  because Svelte pages already require JavaScript to render the `<form>`, so
  relaxing a security header buys nothing for no-JS clients; `onsubmit` +
  `event.preventDefault()` + `window.location.assign(...)` keeps
  `form-action 'none'` intact.
- **Unauthenticated web feedback form (`source = 'web'`)**: ruled out because
  `autobahn`'s proposed-task inbox (`AB-545`, `AB-566`, `AB-551`) already
  handles flag triage with authenticated actor identity and keeps
  `autobahn-server`'s web UI and `researcher serve`'s portal API strictly
  read-only. Reopen only if unmapped profiles (with no autobahn project) need
  browser-based labelling.
