---
status: shipped
opened: 2026-12-10
updated: 2026-12-10
task: AB-158
branch: task/ab-158
prs: []
---
# Web UI: usage and activity pages, daily heatmaps

## Goal

Show token spend by project, task, model and kind (worker attempts, reviews,
lead sessions) in the read-only web UI, and three daily heatmaps (events,
completed tasks, spend), on the overview and on each project page. Extends
[the web UI](2026-12-09-web-ui.md) and uses the lead usage of
[AB-151](2026-12-10-lead-usage.md).

## What shipped

- `/usage?days=N`, a usage section on `/p/KEY`, heatmaps and a spend column
  on `/`, per-attempt tokens and cost on `/t/REF`
  (`crates/autobahn-server/src/web/usage.rs`, `src/web/mod.rs`,
  `templates/web/usage.html`, `usage_tables.html`, `heatmaps.html`,
  `scripts.html`).
- JSON endpoints `/usage.json`, `/heatmaps.json`, `/p/KEY/usage.json`.
- Two service methods. `usage_in_period` (`src/service/accounting.rs`)
  groups a project's attempts, reviews and lead windows from a UTC day on by
  kind, by kind, worker and model, and by task. It is new because
  `project_usage` and `task_usage` have no period and `usage_by_day` has no
  model or task breakdown. `activity_by_day` (`src/service/daily.rs`) is the
  new SQL the task allowed for: events per day, and completions per day
  (events that moved a task to `done`).
- Vendored Chart.js 4.6.3 and `static/charts.js`, served from the binary
  (`crates/autobahn-server/static/`, source and checksum in its README).
- CSP gains `script-src 'self'`.

## Decisions

- Chart.js 4.6.3 (MIT, compatible with the repository's MIT/Apache-2.0).
  The UMD build is 222,343 bytes, a single file with no dependencies. 4.6.3
  was published to npm on 2026-12-06. It draws everything on a canvas,
  labels, legend and tooltips included, so a project key or title passed to
  it is drawn as text; `grep -c 'innerHTML\|new Function\|eval('` on the
  file prints 0, so it runs under a CSP without `'unsafe-eval'` and inserts
  no HTML. It has no calendar heatmap, so `charts.js` draws the heatmaps as
  SVG, building nodes with `createElementNS` and setting text with
  `textContent`, as the task allowed. The file is byte-identical to
  `dist/chart.umd.min.js` in the npm tarball, whose sha512 matched the
  registry's integrity value; sha256
  `aa7281a46b2bee72d57d87f710ff7d4e085b6c44681b0eb79556dd2513c96ea8`.
- The page embeds its data instead of fetching it. The owner fixed the CSP
  as `default-src 'none'` plus `script-src 'self'`, which leaves
  `connect-src` at `'none'`, so `fetch('/usage.json')` from the page would
  be refused. Each page puts the JSON its endpoint serves, from the same
  function, in a `data-usage` or `data-heatmaps` attribute. The endpoints
  still exist and are tested. Reopen if the owner prefers `connect-src
  'self'` over the embedded copy.
- JSON writes `<`, `>` and `&` as `<`, `>`, `&`
  (`safe_json`), so a title cannot start a tag wherever the JSON lands; the
  attribute is also escaped by askama.
- The period is the last N whole UTC days, today included, matching
  `usage_by_day`'s day boundaries; `?days=` accepts 1 to 365, default 30,
  and the pages link 7, 30, 90 and 365. Heatmaps always cover 365 days.
- Tokens shown as one figure are input + output + cache read + cache write
  (`UsageTotals::tokens`).
- Completions are counted from events, not from task state, so a day keeps
  its count after a task is reopened: `task_completed` and `task_released`
  with `state` done, and `task_updated` with `state.to` done
  (`DONE_EVENT` in `src/service/daily.rs`).
- Colours: heatmap ramp `#e4e6ea`, `#67a9cf`, `#3690c0`, `#02818a`,
  `#014636`; kinds `#0072b2`, `#d55e00`, `#6a3d9a`; tokens line `#1d1d1f`.
  None is a status-badge or workstream colour (`templates/web/base.html`).
  No text sits on a data colour, so the 4.5:1 text rule does not apply to
  them; each square's value is in its SVG `title`.
- The overview's spend cell is `<td class="n spend">`, so the existing test
  that reads the `<td class="n">` count cells is unchanged.
- The task page's "attempt breakdown" is a Tokens and Cost column in the
  Attempts table, from `task_usage`'s attempt lines, and a link to it from
  the usage section. The per-turn breakdown (`attempt_usage`) stays in MCP
  and `/api`, which need a token.

## Ruled out

- ECharts: Apache-2.0 and has a calendar heatmap, but the full build is
  about 1 MB. Reopen if more chart types are needed than Chart.js offers.
- uPlot: small (about 50 KB) but built for time series; a categorical bar
  chart by project needs custom axis code. Reopen if Chart.js's size
  matters.
- Frappe Charts: has a GitHub-style heatmap, but its last release was in
  2021. Reopen if it is maintained again.
- Server-rendered heatmaps with no script: the owner asked for charts from a
  JavaScript library.

## Verification

Router tests in `crates/autobahn-server/tests/web.rs`:
`usage_page_shows_spend_by_project_model_kind_and_top_tasks`,
`usage_json_carries_the_page_figures`,
`heatmaps_count_events_completions_and_spend_per_day`,
`a_hidden_project_is_absent_from_usage_pages_json_totals_and_heatmaps`,
`usage_pages_and_json_refuse_a_disallowed_host_and_writes`,
`every_ui_response_carries_the_script_csp`,
`the_vendored_scripts_are_served_as_javascript_with_the_recorded_checksum`,
`html_in_titles_and_names_reaches_the_json_escaped`,
`overview_shows_heatmaps_and_a_spend_column_after_status`,
`project_page_has_a_usage_section_below_the_board_and_legend`,
`task_page_shows_usage_per_attempt`, `the_period_leaves_out_older_records`;
unit tests in `src/web/usage.rs`. `cargo test -p autobahn-server --test web`:
43 passed.

Mutations, each run against the full `web` test binary and restored:

| Mutation | Fails |
|---|---|
| `visible_projects` keeps hidden projects | hidden-project, heatmaps, usage page, usage JSON, period tests |
| `script-src 'self'; ` removed from `CSP` | `every_ui_response_carries_the_script_csp` |
| `safe_json` stops escaping `<` | `html_in_titles_and_names_reaches_the_json_escaped` |
| Host check disabled | both disallowed-host tests |
| `/usage.json` routed with `any` | `usage_pages_and_json_refuse_a_disallowed_host_and_writes` |
| One digit of the README sha256 changed | checksum test |
| `DONE_EVENT` matches `review` instead of `done` | heatmaps and usage JSON tests |
| Attempts query binds `i64::MIN` instead of the period start | `the_period_leaves_out_older_records` |
| Lead windows not filtered by the period | `the_period_leaves_out_older_records` |
| `/p/KEY/usage.json` skips the hidden check | hidden-project test |

Browser check: a temporary test (not committed) served the test world with
events spread over 200 past days, and headless Chrome took screenshots of
`/`, `/usage` and `/p/WEB` under the real CSP. The bar chart, the daily bar
and line chart and the three heatmaps drew; the cost and tokens buttons
appeared; titles containing `<u>` showed as text. The screenshots showed the
last month label clipped at the heatmap's right edge, fixed by widening the
SVG by 16 px. The toggle was not clicked, and nothing was checked in another
browser.

## Left to do

- Click the heatmap's cost/tokens toggle in a real browser; only its
  initial state was seen.
- The overview now calls `usage_in_period` per project for the spend column
  and `activity_by_day` and `usage_by_day` per project for the heatmaps, on
  top of `project_brief`; with many projects this may be slow. Not measured.
