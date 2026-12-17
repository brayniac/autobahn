---
status: shipped
opened: 2026-12-17
updated: 2026-12-17
task: AB-177
branch: task/ab-177
prs: []
commits: [4c498ab]
---

# Web UI: overview `/` live refresh without a reload

## Goal

Make the projects overview `/` update badges, task counts, last activity,
recent memory activations, and heatmaps without a full page reload, by polling
the existing `/overview.json?days=<current>` endpoint while the tab is visible.
This reopens the condition recorded in
[the Svelte migration entry](2026-12-10-web-ui-svelte.md) Section 4 ("Reopen if
a page needs to refresh without a reload; it would then need
`connect-src 'self'`") and follows
[the overview Svelte port](2026-12-11-web-ui-overview.md).

Scope boundary: only `/` polls; the HTML shell's embedded JSON and
`/overview.json`'s shape stay unchanged; server push (SSE/WebSocket) and
conditional GET/ETag are left out.

## What shipped

- `crates/autobahn-server/src/web/mod.rs`: added `connect-src 'self'` (and
  nothing else new) to `CSP`:
  `default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'`.
  Updated the `CSP` doc comment to state the new policy and note that the
  middleware sends it on every UI response, widening the policy for all pages.
  Updated the module doc comment in `crates/autobahn-server/src/web/usage.rs`.
- `crates/autobahn-server/tests/web.rs`: updated `WANT_CSP` so
  `every_ui_response_carries_the_script_csp`, `doc_and_about_json_carry_the_script_csp`,
  and `the_app_assets_a_shell_links_are_embedded_and_cached_immutably` assert
  the exact new header; added
  `overview_json_reflects_task_claim_and_move_to_review_with_connect_src_csp`
  checking live `/overview.json` updates across task claim and release to
  review plus exact `WANT_CSP` on `/` and `/overview.json?days=30`.
- `web/src/lib/overviewRefresh.ts`: `OVERVIEW_REFRESH_MS = 30_000`,
  `formatUpdatedUtc`, and `isOverviewData` (structural guard against
  non-overview JSON payloads).
- `web/src/pages/Overview.svelte`: `$effect`-managed 30 s interval polling
  `/overview.json?days=<current>` (`cache: "no-store"`,
  `credentials: "same-origin"`, `Accept: application/json`, `AbortController`
  aborted on unmount). Pauses on `document.visibilityState === "hidden"`,
  fetches once on hidden-to-visible transition, skips overlapping requests via
  `inFlight`, keeps last data with a `.refresh-note` stale note (with UTC last
  update time) on HTTP non-2xx / network rejection / invalid JSON and clears it
  on the next successful poll, and stops silent interval polling on `401` while
  showing a session-expired note with a `Retry` button (recovering and
  resuming the interval on a successful `Retry` or visibility resume).
- `web/src/theme.css`: added `.refresh-note` and `.refresh-note button` rules
  using existing spacing/font tokens (no new colours or hex values).
- `crates/autobahn-server/web-dist/`: rebuilt from source (`npm run build`).
- `web/test/overview.test.ts`: 7 new vitest tests with fake timers and mocked
  `fetch` covering the 30 s interval and `?days=`, pause/resume on visibility
  (including mounted hidden and duplicate `visible` events), in-flight skip,
  failure (500, network error, bad JSON) + `lastUpdated` advance + recovery,
  `401` session-expired without silent retries + `Retry` and visibility
  recovery, and in-place `Heatmap` updates across polls (3 SVG elements reused,
  exact rect counts, Spend toggle preserved, listener and timer cleaned up on
  unmount).
- `web/test/usageChartLifecycle.test.ts`: added a prop-update lifecycle test
  confirming `UsageChart.svelte` destroys the previous Chart.js instance and
  removes its `matchMedia` listener on `rerender`.
- Updated `docs/design.md` ("Web UI"), `CHANGELOG.md` (`## Unreleased` ->
  `### Changed`), and this journal entry.

## Decisions (and why)

- **Single constant interval (`OVERVIEW_REFRESH_MS = 30_000`) in
  `web/src/lib/overviewRefresh.ts`**: keeps the cadence in one place and lets
  tests assert both the exact default (`30_000`) and boundary timing
  (`OVERVIEW_REFRESH_MS - 1` vs `OVERVIEW_REFRESH_MS`).
- **No immediate fetch on mount**: the HTML shell already embeds fresh data on
  initial load; polling starts on the interval (or on first visibility when
  mounted hidden) so page load stays a single request.
- **`inFlight` guard kept across visibility hide instead of aborting on hide**:
  aborting on hide and re-fetching on quick hide/show could overlap if an
  upstream or test stub ignores `AbortSignal`; keeping `inFlight` guarantees no
  overlapping requests while `AbortController` still aborts on unmount.
- **`401` stops the interval rather than retrying every 30 s**: avoids silent
  background 401 loops after a reverse-proxy/OIDC session expires, while still
  letting the user recover without a full reload via `Retry` or by signing in
  on another tab and returning (`visibilitychange` triggers one check and
  restarts the interval on 200).
- **Heatmaps on `/` have no Chart.js instances**: `Overview.svelte` renders
  only `Heatmap.svelte` (three reactive SVGs). Because `Overview.svelte`
  replaces `current` (`let current = $derived(data)`) without re-keying
  `<Heatmap>`, Svelte updates the existing 3 `<svg>` elements in place and
  preserves the user's Spend cost/tokens toggle. `UsageChart.svelte` is also
  covered with a new prop-update lifecycle test in `usageChartLifecycle.test.ts`
  for pages or future updates that host Chart.js instances.

## Ruled out

- **Server push (SSE or WebSocket)**: requires a server-side change feed and
  long-lived connection handling behind a reverse proxy; polling `/overview.json` needs
  no server-side state. Reopen if polling load shows up in `/usage` or server
  logs, or if multiple pages need live updates.
- **ETag / version field on `/overview.json`**: optional and not needed at a
  30 s single-page poll cadence; keeps `/overview.json`'s shape and headers
  untouched. Reopen if `/overview.json` response bandwidth or query cost
  becomes noticeable under multiple open tabs.

## Verification

Run on macOS arm64 (Node v26.15.0, npm 11.21.3, Rust cargo 1.100.0) on commit
`4c498ab` (the last code/asset change):

- `cargo fmt --all -- --check`: exit 0.
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: exit 0.
- `ulimit -n 4096 && cargo test --workspace --all-targets --locked`: exit 0
  (2,029 passed, 0 failed, 10 ignored across all workspace crates;
  `autobahn-server/tests/web.rs`: 81 passed, 0 failed, 1 ignored;
  `ulimit -n 4096` was needed because the worker shell's default `ulimit -n`
  was 256, causing `EMFILE` in `autobahn-client/tests/dispatch.rs`).
- `bash scripts/ci-web.sh`: exit 0 (eslint, prettier, `svelte-check` 0 errors /
  0 warnings, vitest 13 files / 215 passed including 22 in `overview.test.ts`
  and 2 in `usageChartLifecycle.test.ts`, Vite build, `web-dist` matches
  source).

Not checked: live rendering and polling in Chrome, Firefox, or Safari (no
browser in CI).

### Mutations checked

Each mutation was applied against a backup outside the repository, confirmed
with exact occurrence count = 1, tested via direct exit code, and restored
(verified by clean `git diff`):

| ID | Mutation | Failing test(s) |
|---|---|---|
| M1 | Remove `connect-src 'self'; ` from `CSP` in `crates/autobahn-server/src/web/mod.rs` | `every_ui_response_carries_the_script_csp`, `overview_json_reflects_task_claim_and_move_to_review_with_connect_src_csp` (exit 101) |
| M2 | Change `OVERVIEW_REFRESH_MS` from `30_000` to `15_000` in `overviewRefresh.ts` | `polls /overview.json?days=<current> on the interval and updates in place`, `keeps last data and shows a stale note...` |
| M3 | Hardcode `/overview.json?days=30` instead of `?days=${days}` in `Overview.svelte` | `polls /overview.json?days=<current> on the interval and updates in place` |
| M4 | Remove `stopTimer()` on hidden in `onVisibilityChange` | `pauses while hidden and fetches once on becoming visible` |
| M5 | Remove `void poll()` on visible in `onVisibilityChange` | `pauses while hidden and fetches once on becoming visible`, `does not poll when mounted hidden...`, `shows a session-expired note once on 401...` |
| M6 | Remove `document.visibilityState === "hidden"` check in `startTimer()` | `does not poll when mounted hidden until the tab becomes visible` |
| M7 | Bypass `if (!wasHidden) return;` in `onVisibilityChange` | `pauses while hidden and fetches once on becoming visible` |
| M8 | Remove `\|\| inFlight` guard in `poll()` | `skips interval ticks and visibility resumes while a request is in flight` |
| M9 | Omit `refreshState = "stale"` on `!res.ok` | `keeps last data and shows a stale note on HTTP 500, network error, or bad JSON, then clears on success` |
| M10 | Bypass `if (!isOverviewData(parsed))` check | `keeps last data and shows a stale note on HTTP 500, network error, or bad JSON, then clears on success` |
| M11 | Omit `refreshState = "ok"` on successful poll | `keeps last data and shows a stale note...`, `shows a session-expired note once on 401...` |
| M12 | Omit `lastUpdated = new Date()` on successful poll | `keeps last data and shows a stale note on HTTP 500, network error, or bad JSON, then clears on success` |
| M13 | Omit `stopTimer()` on HTTP `401` | `shows a session-expired note once on 401 without retrying silently, and recovers on Retry or visibility resume` |
| M14 | Set `refreshState = "stale"` instead of `"expired"` on HTTP `401` | `shows a session-expired note once on 401 without retrying silently, and recovers on Retry or visibility resume` |
| M15 | Omit `document.removeEventListener("visibilitychange", onVisibilityChange)` on unmount | `updates heatmaps in place across polls without leaking SVG nodes or listeners` |
| M16 | Omit `disposed = true` and `stopTimer()` on unmount | `updates heatmaps in place across polls without leaking SVG nodes or listeners` |
| M17 | Wrap `<Heatmap>` in `{#key current}` so SVGs recreate on each poll | `updates heatmaps in place across polls without leaking SVG nodes or listeners` |
| M18 | Omit `chart.destroy()` in `UsageChart.svelte` cleanup | `redraws once on a scheme change, with the new colours`, `destroys the previous chart and listener when the report prop updates` |

## Left to do

None for AB-177. Live browser testing in Chrome/Firefox/Safari is not run in
CI (see `2026-12-10-web-ui-svelte.md` infra follow-up).
