---
status: shipped
opened: 2026-12-11
updated: 2026-12-11
task: AB-169
branch: task/ab-169
prs: []
---

# Web UI: the overview `/` on the Svelte app

## Goal

Port `/` to the Svelte app, the sixth page of the migration in
[the Svelte entry](2026-12-10-web-ui-svelte.md), with the heatmaps as a Svelte
component. The badge rules ([AB-161, AB-173, AB-175](2026-12-09-web-ui.md)),
the relative last-activity strings, `?days=`, the spend column and the row
order stay as they were; `templates/web/overview.html` is removed.

## What shipped

- `src/web/mod.rs`: `overview_data` builds `app::OverviewData`; `overview`
  fills the `overview.html` shell with it and `overview_json`
  (`/overview.json`) serves it, under the same Host check. `status_badge` and
  `rel_age` are unchanged and still decide; the JSON carries each row's badge
  `label`, `class` and `reason`, `last_activity` and `last_activity_at`.
  The `OverviewPage` and `ProjectRow` template types are gone.
- `src/web/app.rs`: `OverviewData`, `OverviewRow`, `OverviewBadge`; ts-rs
  derives on them and on `HeatDay` and `Heatmaps` (`usage.rs`), added to
  `bindings()`; `api.ts` regenerated.
- `web/overview.html`, `src/overview.ts`, `src/pages/Overview.svelte`,
  `src/lib/Heatmap.svelte` (the three heatmaps and the cost/tokens toggle) and
  `src/lib/heatmap.ts` (the calendar geometry and levels as functions the
  tests call without a DOM). `format.ts` gains `num()`.
- Tests: `web/test/heatmap.test.ts`, `web/test/overview.test.ts`; the router
  tests in `tests/web.rs` read the page's data block instead of table HTML
  (`overview_badges_name_the_rule_behind_them` keeps every fixture and every
  expected label, class and reason).

## Decisions

- Spend is `spend_usd: f64` and the page formats it with `usd()`, not a
  string made in Rust, so the heatmap's cost view and the column use one
  formatter. `usd()` rounds as `{:.2}` does, so the column is the same as it
  was.
- `OverviewRow.inactive` is `#[serde(skip)]`: it only orders the rows on the
  server, and the page draws them in the order given.
- The period links are a constant in `Overview.svelte` (7, 30, 90, 365), as
  in `Usage.svelte`; they must match `OFFERED_DAYS` in `usage.rs`.
- The heatmap squares keep the classes `l0`..`l4` and the theme fills them
  from `--heat-0`..`--heat-4`, so a colour scheme change needs no redraw (the
  charts, which read colours in script, do). `heatmap.test.ts` checks that the
  theme maps each class to its own variable and defines all five in the dark
  set.
- The heatmap renders month labels before the squares, where `charts.js`
  interleaved them. The labels do not overlap any square, so the picture is
  the same.
- `static/charts.js` is unchanged. Its heatmap and chart code is still used by
  `/p/KEY` (AB-170), and the overview used nothing that page does not. The
  vendored Chart.js and its checksum test stay until then.
- The cost heatmap's text now uses `usd()`, so a tie such as $0.125 reads
  $0.12, where `charts.js` read $0.13.

## Verification

Old and new pages compared on 2026-12-11 against two seeded databases, each
at 30 and 7 days: the router tests' `badge_world` (20 projects covering every
badge rule, one of them hidden) and `usage_world` (usage, a completion and a hidden
project with large figures). A throwaway test dumped the old page's HTML from
`main` and the new shell, and a throwaway vitest file (deleted afterwards)
parsed the old HTML in jsdom, ran the old `charts.js` on it, rendered
`Overview.svelte` with the new data, and compared:

- the header cells, and for each row the link (href, title, text), the badge
  (class, `title`, text) and every other cell (class, `title`, text);
- the period line and its links, the `<h1>`, `<h2>`, and the notes;
- each heatmap's heading, buttons with `aria-pressed`, the SVG size and every
  SVG element (tag, attributes, text, parent), sorted, and the caption.

All four pairs were equal. Rows differ in the last-activity timestamp between
the two dumps in `usage_world`, which uses the wall clock; it was masked.
Mutation: changing a heatmap level (`max + 1` in `grid()`) failed the
comparison and two `heatmap.test.ts` tests; reverted.

The review of this change repeated the comparison in headless Chrome: the
old and new `serve` against copies of the same seeded databases (the badge
world, and the usage world with a project whose name holds HTML), `?days=`
unset, 7, `abc`, `-5` and an overflow. The visible text, every link, badge,
cell `title` and SVG square matched, apart from the new "Data as JSON" line.
Screenshots at 1280, 375 and 360 px in light and dark matched the old page,
and the cost/tokens toggle behaved the same.

Tests added after review, each seen to fail on its mutation:

- distinct counts in `overview.test.ts` (one column showing another's number
  fails) and the period's from/to text (swapping them fails);
- one badge per class (`with-lead` drawn as `needs-you` fails);
- a part week at the start labels its month (dropping `|| t === first` in
  `grid()` fails);
- `Heatmap.svelte` neither watches the colour scheme nor sets a fill; this
  replaces a scheme-change test that could not fail.

Not checked: Firefox and Safari.
