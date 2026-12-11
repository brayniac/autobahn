---
status: shipped
opened: 2026-12-10
updated: 2026-12-10
task: AB-168
branch: task/ab-168
prs: []
---

# Web UI: `/usage` on the Svelte app

## Goal

Port `/usage` to the Svelte app, the fifth page of the migration in
[the Svelte entry](2026-12-10-web-ui-svelte.md), and move Chart.js into
`web/` as an npm dependency. The figures, `?days=` handling, notes and tab
title stay as they were; `templates/web/usage.html` is removed.

## What shipped

- `src/web/usage.rs`: `usage_page` fills the `usage.html` shell with the
  `Report` that `/usage.json` already serves, so the page data and the JSON
  are one value. The `UsagePage` template is gone.
- ts-rs derives (test builds only) on `Report`, `Period`, `Spend`, `Kinds`,
  `ProjectSpend`, `ModelRow`, `TaskRow`, `DaySpend`, `UsageTotals` and
  `SpendKind`; they are in `bindings()` and `api.ts` is regenerated.
- `web/usage.html`, `web/src/usage.ts`, `web/src/pages/Usage.svelte`,
  `web/src/lib/UsageChart.svelte` (draws either chart), and
  `web/src/lib/usageChart.ts` (the data mapping and the palette reader, as
  functions the tests call without a canvas).
- `chart.js` 4.6.3 in `web/package.json`, exact. `UsageChart.svelte`
  registers only `BarController`, `BarElement`, `CategoryScale`, `Legend`,
  `LinearScale`, `LineController`, `LineElement`, `PointElement` and `Tooltip`.

## Decisions

- Both charts (by project and per day) are components, not only the per-day
  one, because the page has no other use for the vendored script.
- The chart reads `--chart-*` through `getComputedStyle` each time it is
  drawn, and `UsageChart.svelte` destroys and redraws it on a
  `prefers-color-scheme` change, as `static/charts.js` does.
- The period links (7, 30, 90, 365) are a constant in `Usage.svelte` rather
  than a field of the JSON, so `/usage.json` is unchanged. Reopen if
  `OFFERED_DAYS` in `usage.rs` changes: the two lists must match.
- `CHART_JS_PATH`, `CHARTS_JS_PATH`, `static/` and the vendored-checksum test
  stay: `/` and `/p/KEY` still load them for their heatmaps and charts
  (AB-169, AB-170). `charts.js`'s `usageCharts` is still used by `/p/KEY`, so
  nothing in it was removed.

- Costs are formatted by `usd()` in `web/src/lib/format.ts`, which matches
  Rust's `{:.2}`: an exact tie (a cost that is an odd multiple of 1/8 dollar)
  rounds to even, where `toFixed(2)` rounds it up (0.125 is 0.12, not 0.13).
- Chart.js is imported by part and registered by part, so the bundle is only
  partly tree-shaken: `usage-*.js` is 192 KB against 225 KB with
  `registerables`. Four scale classes that are not registered (logarithmic,
  radialLinear, time, timeseries) stay in the bundle.
- `build.license` is on in `web/vite.config.ts`: the minifier strips
  Chart.js's MIT banner, so Vite writes `web-dist/.vite/license.md` instead.

## Verification

- `scripts/ci-web.sh`, `cargo fmt --all -- --check`, clippy with
  `-D warnings` and `cargo test --workspace --all-targets --locked` pass.
- Router tests in `tests/web.rs`:
  `usage_page_carries_the_json_figures_and_the_notes` (page data equals the
  JSON), the hidden-project, Host, method, CSP and `?days=` tests run over
  `/usage` as before.
- `web/test/usageChartLifecycle.test.ts` mocks `chart.js` and checks that a
  `change` of the colour scheme destroys each chart once and draws a new one
  with the new `--chart-*` values, and that unmounting destroys the chart and
  removes the listener. Each of four mutations fails it: no `destroy` in
  `redraw`, no `destroy` in the cleanup, no `removeEventListener`, the
  palette read once.
- `web/test/format.test.ts`: the cent rounding.
- `web/test/theme.test.ts` now also rejects a quoted colour name in a
  `.svelte` script block (mutation: `Chart.defaults.color = "red"` fails).
  AB-174 tracks the remaining gaps in that test: background-only rules,
  component `<style>` blocks, the `style:` directive, and colour words in
  markup prose.
- `web/test/usage.test.ts`: the chart data mapping, colours taken from the
  palette it is given, and the palette read from the CSS variables.
