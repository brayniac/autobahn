---
status: open
opened: 2026-12-16
updated: 2026-12-16
task: AB-1170
branch: task/ab-1170
prs: []
---

# Research portal in the autobahn web UI: design

Related:
- [docs/research-portal.md](../../docs/research-portal.md) (the design)
- [crates/researcher/docs/design-feedback.md](../../crates/researcher/docs/design-feedback.md) (earlier standalone HTML plan, now cross-referenced)
- [Web UI on Svelte + Vite + TypeScript](2026-12-10-web-ui-svelte.md)
- [Where research-flag tasks live](2026-12-14-research-flags.md)
- [Papers list and search page in `researcher serve`](2026-12-15-researcher-papers-page.md)
- [Reading accept and decline of proposed flags as feedback](2026-12-15-researcher-accept-decline-feedback.md)

## Goal

Design the unified research portal under `autobahn-server`'s Svelte web UI
(`/research/*`) backed by a read-only, versioned JSON API in `researcher serve`
(Option B, owner decision 2026-12-16), replacing the standalone HTML plan for
later portal pages and dropping the unauthenticated web feedback form in favour
of `autobahn`'s proposed-task inbox.

## Current result

Design written in `docs/research-portal.md` and cross-referenced from
`crates/researcher/docs/design-feedback.md`. Every cited file path, route,
table, symbol, and existing measurement was checked against the live tree at
`8c48be34`. Design-only change; no Rust or Svelte code was modified. Outcome
open: the implementation tasks (P1, P2a, P2b, updated `AB-576`, updated
`AB-577a`/`AB-577b`, and the deployment follow-up) are specified in
`docs/research-portal.md` section 6 for the lead to file/update.

## Decisions (and why)

- **Process and data ownership (Option B, owner decision 2026-12-16)**:
  `researcher serve` keeps owning `researcher.db`, `profiles-repo`, `/stream`,
  and the planned `AB-565` write API, exposing read-only `/api/v1/*` JSON
  endpoints (`health`, `overview`, `day/{date}`, `papers`, `papers/{*id}`,
  `runs`, `digest`, `feedback`). `autobahn-server` takes an optional
  `--researcher-url` (`AUTOBAHN_RESEARCHER_URL`), serves `/research/*` and
  matching `.json` endpoints in its Svelte MPA, and hides the `Research` nav
  tab and unmounts `/research*` when unset.
- **Local versioned wire structs instead of `autobahn-types`**: `crates/researcher`
  (`0.9.4`) and `crates/autobahn-server` (`0.1.28`) ship independently as
  separate `.deb` packages. Local structs with `"api_version": 1`,
  `#[serde(default)]`, no `deny_unknown_fields`, `/api/v1/health` capability
  discovery, and a workspace contract test enforce real mixed-version
  compatibility. Reopen if a third consumer needs the same wire types.
- **Keep `tiny_http` in `researcher serve` for read-only v1, with hardening**:
  enable `rusqlite`'s `hooks` feature, raise `SERVE_THREADS` from `4` to `8`,
  cap heavy portal/API SQLite queries at `4` concurrent slots (so `/stream` and
  `/api/v1/health` are not starved), and enforce panic-safe per-request SQLite
  `progress_handler` deadlines (`9 s` / `4.5 s` -> `504`, cleared and
  `busy_timeout` restored unconditionally after `catch_unwind` returns) shorter
  than `autobahn-server`'s `reqwest` timeouts (`10 s` / `5 s`).
  Reopen migration to `axum` when `AB-565` (write API) lands.
- **Wildcard paper-detail routes (`/api/v1/papers/{*id}`,
  `/research/papers/{*id}`, `/research/papers.json/{*id}`)**: old-style arXiv
  IDs contain `/` (e.g. `cs/0701001`, `crates/researcher/README.md:198`), and
  new-style IDs contain `.`; matches the existing `/d/{project}/{*path}` +
  `/d.json/{project}/{*path}` pattern in `crates/autobahn-server/src/web/mod.rs:162-164`.
- **Two-layer `--ui-exclude-project` enforcement**: extend `Hidden::load` to
  collect all `project_key_aliases` (rename and merge aliases) for every hidden
  project ID and send that full set in `exclude_projects=...` to `researcher`
  so counts, heatmaps, activity, `none_profiles`, historical tables, and
  pagination never leak hidden projects; `autobahn-server` also post-filters
  after resolving `task_ref`s via `Service::task_states_by_refs` (batched,
  alias-aware, at most 2 SQLite queries per page, avoiding N+1).
- **Nav tab visibility via `#autobahn-ui` data block in `app::shell`**: keeps
  existing `.json` endpoints (`/overview.json`, `/inbox.json`, etc.) unchanged
  while letting `Layout.svelte` toggle the `Research` link (and `base.html`
  during the remaining `/t/{ref}` Askama transition).
- **Preserve `CSP` verbatim (`form-action 'none'`, `default-src 'none'`)**:
  Svelte filter/search forms use `onsubmit` + `event.preventDefault()` +
  `window.location.assign(...)` with `URLSearchParams`, and pagination/sorting
  use plain `<a href>`. No `fetch`, no `{@html}`, and no CSP weakening.
- **Fast mirror summary in `AB-576`**: `mirror::status` calls `mirror::wanted`,
  which joins and sorts all wanted papers against `gcs_objects` in memory;
  `/api/v1/runs` must instead read lightweight aggregates over `pdfs`/`texts`
  plus the latest `mirror` row in `runs`.
- **Standalone `researcher serve` HTML kept as minimal frozen fallback**:
  existing `/`, `/days`, `/day/<date>`, and `/papers` share structured data
  builders with `/api/v1/*` for consumer instances without `autobahn-server`;
  all new portal UI (`AB-576`, `AB-577`) is built only in `autobahn-server`'s
  Svelte app.

## Ruled out

- **Option A (`autobahn-server` reading `researcher.db` directly)**: ruled out
  by owner decision (2026-12-16); couples schema version, migrations, 1M-row
  SQLite page cache, and `profiles-repo` filesystem access. Reopen only if
  loopback HTTP latency becomes a measured bottleneck.
- **Sharing `/api/v1/*` structs in `autobahn-types`**: ruled out due to
  independent release schedules between `researcher` and `autobahn-server`.
  Reopen if a third consumer needs the wire structs and drift recurs.
- **Immediate migration of `researcher serve` to `axum`**: ruled out for
  read-only v1 because SQLite queries are synchronous `rusqlite` regardless;
  reopen for `AB-565` write API.
- **Relaxing `form-action 'none'` in `web/mod.rs`**: ruled out because Svelte
  pages already require JS to render the form.
- **Unauthenticated web feedback form (`source = 'web'`)**: ruled out because
  `autobahn`'s proposed-task inbox (`AB-545`, `AB-566`, `AB-551`) handles flag
  triage with actor identity. Reopen only if unmapped profiles require browser
  labelling.

## Left to do

Implementation tasks specified in `docs/research-portal.md` section 6 (for the
lead to file/update):

- P1: `researcher serve` JSON API v1 (`health`, `overview`, `day/{date}`,
  `papers`) + `tiny_http` concurrency cap and `progress_handler` timeouts.
- P2a: `autobahn-server` `--researcher-url`, `ResearchClient`,
  `Service::task_states_by_refs`, `Research` nav tab, `/research` and
  `/research/day/{date}` Svelte pages + contract tests.
- P2b: `autobahn-server` `/research/papers` Svelte page.
- `AB-576` (updated): `runs` table (schema v12), `judge`/`daily.sh`/`mirror`
  recording, `/api/v1/runs`, and Runs/Mirror section in `Research.svelte`.
- `AB-577a` + `AB-577b` (updated): `/api/v1/papers/{*id}`, `/api/v1/digest`,
  `/api/v1/feedback` and corresponding Svelte pages (`ResearchPaper.svelte`,
  `ResearchDigest.svelte`, `ResearchFeedback.svelte`), replacing the web
  feedback form with inbox links.
- Operational follow-up: configure `AUTOBAHN_RESEARCHER_URL` in
  `/etc/autobahn/server.env` and update READMEs.
