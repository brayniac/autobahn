---
status: shipped
opened: 2026-12-11
updated: 2026-12-11
task: AB-170
branch: task/ab-170
prs: []
---

# Web UI: the project page `/p/KEY` on the Svelte app

## Goal

Port `/p/KEY` to the Svelte app, the last page that loaded the vendored
Chart.js, then delete the legacy chart path. Part of the migration in
[the Svelte entry](2026-12-10-web-ui-svelte.md). `?ws=`, the usage section,
recent activity and the docs list keep their behaviour.

## What shipped

- `src/web/mod.rs`: `project` builds `app::ProjectData` and fills the
  `project.html` shell. `workstream_colors` is unchanged and still decides the
  palette index, which the JSON carries on each card's `ws` and each legend row
  (`color`, 0 to 9). The `ProjectPage` template is gone, as are the `Card`,
  `Column` and `WsRow` structs; `app::WsTag` is shared with the still-askama task page.
- `src/web/app.rs`: `ProjectData`, `BoardColumn`, `BoardCard`, `WsTag`, `WsRow`,
  `EventRow`, `DocRef`, `DocRow`; `PeriodLink` (usage.rs) gains ts-rs. `api.ts`
  regenerated.
- `web/project.html`, `src/project.ts`, `src/pages/Project.svelte`,
  `src/lib/UsageTables.svelte` (the three usage tables, now shared with
  `Usage.svelte`), `docHref` and `wsHref` in `data.ts`.
- Removed: `templates/web/project.html`, `heatmaps.html`, `scripts.html`,
  `usage_tables.html`; `crates/autobahn-server/static/`; `CHART_JS_PATH`,
  `CHARTS_JS_PATH`, their routes and handlers; the checksum test; the
  askama-only helpers in `usage.rs` (`Spend::cost`, `without_usage`,
  `kind_rows`, `kind_label`).
- Tests: `web/test/project.test.ts` (board, filter heading, note, truncation
  line, legend, usage section, tab title, chart lifecycle: one draw, one redraw
  per scheme change, destroy on unmount). `tests/web.rs`: the `/p/KEY` tests
  read the shell's data block; new `an_unfiltered_board_says_how_many_open_tasks_it_leaves_out`
  and `the_vendored_chart_scripts_are_gone`.

## Decisions

- `period_links` come from the server, as before, so the rule "keep a known
  `?ws=`" stays in one place. Alternative: compute them in the page; rejected
  because the page would need the known-slug check too.
- No `/p/KEY.json` endpoint: it was not asked for, and `/p/KEY/usage.json` covers
  the usage data. A `/p.json/KEY` route, like `/d.json/KEY/path`, would not
  clash. Tests read the data block. Reopen if a consumer needs it.
- `'unsafe-inline'` stays in `style-src` because the task page is still askama.

## Comparison with the old page

Old (722e439) and new `serve` against one seeded database (WEB with 5 workstreams
including HTML in a name, 111 tasks, usage records), headless Chrome DOM dumped
and normalised, for no filter (which is also the truncated board: 10 open tasks
not shown), `?ws=login`, `?ws=-`, `?ws=nope`, `?ws=billing`, `?ws=login&days=7`.
Differences, all intended:

- Tables have `<thead>`/`<tbody>` (the old parser added only an implicit `tbody`).
- The chart's wrapper `<div data-usage=...>` and the `data-chart`, `data-usage`,
  `data-heatmaps` attributes are gone.
- Heatmap month labels come before the squares in the SVG (as on `/`).
- The cost heatmap rounds a half cent to even ($0.125 is $0.12; it was $0.13).

Screenshots of `/p/WEB`, `?ws=login`, `?ws=nope` in Chrome at 1280x2600 were
byte-identical between old and new. Caveat: `--blink-settings=preferredColorScheme=1`
did not switch Chrome to dark here (the "dark" shots render light), so dark mode
and the heatmap/usage area below the first 2600 px were checked by the DOM diff
only, not by eye. The theme variables are unchanged.
