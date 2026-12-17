---
status: shipped
opened: 2026-12-16
updated: 2026-12-17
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

Shipped. The design is `docs/research-portal.md` (be5a35e1, #199). Every item
of its section 6 has landed:

| Item | Change |
| --- | --- |
| P1: `researcher serve` JSON API v1 | 4d1723b1 (#201, AB-1229) |
| P2a: `--researcher-url`, `/research`, `/research/day/{date}` | bf85ac89 (#205, AB-1230) |
| P2b: `/research/papers` | ae634243 (#212, AB-1232) |
| Paper detail, digest and feedback API | b267e364 (#206, AB-1231) |
| Paper detail, digest and feedback pages | 16c695db (#214, AB-577) |
| `runs` table, `/api/v1/runs`, run status on `/research` | 65147360 (#217, AB-576) |
| READMEs: the setting and the pages | the change that closes this entry (AB-1233) |

They were released in autobahn-server 0.1.30 and researcher 0.9.5, and turned
on with `AUTOBAHN_RESEARCHER_URL` on the production server on 2026-12-17.
Verified there on that day with `curl -s -o /dev/null -w '%{http_code}'`:
`/research`, a day, the paper list, one paper, the digest and feedback pages
each give 200, and so do `/`, `/usage` and `/p/AB`. `curl -s` on
`/research.json` returns 17 profiles.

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

Nothing. The write API (AB-565) is separate work.
