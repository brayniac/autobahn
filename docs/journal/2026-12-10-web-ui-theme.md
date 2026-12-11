---
status: shipped
opened: 2026-12-10
updated: 2026-12-10
task: AB-172
branch: task/ab-172
prs: []
---
# Web UI: dark mode and responsive layout through one theme stylesheet

## Goal

The owner decided on 2026-12-10 that the web UI gets a dark mode and a
responsive layout now, through one shared theme stylesheet every page uses,
without waiting for the Svelte migration
([the Svelte entry](2026-12-10-web-ui-svelte.md)) to finish. Dark mode
follows the system setting (`prefers-color-scheme`) only: no toggle, no
script. The CSP stays as it is.

## What shipped

- `web/src/theme.css`: the colour tokens as custom properties (a light set
  equal to the colours before this change, and a dark set under
  `@media (prefers-color-scheme: dark)`), `color-scheme: light dark`,
  spacing, radii, the 44 px tap minimum and font sizes; then every shared
  rule, written against the tokens; then the media queries.
- `web/vite.config.ts`: `theme.css` is its own Rollup input, so it builds
  to one file, `web-dist/assets/theme-<hash>.css`. The plugin `themeLink()`
  inserts `<link rel="stylesheet" href="/assets/theme-<hash>.css">` after
  `</title>` in every page shell, ahead of the page's script and stylesheet.
  It throws if the bundle has no theme or more than one.
- `crates/autobahn-server/build.rs`: finds the one `assets/theme-*.css` in
  `web-dist/` and writes `THEME_CSS_PATH` beside `WEB_ASSETS`; a
  `web-dist/` with none or several stops the build. `web::THEME_CSS_PATH`
  re-exports it.
- `templates/web/base.html`: the inline `<style>` is gone; it links
  `THEME_CSS_PATH`. The error page extends it, so it is themed too.
- `web/src/app.css`: the copy of base.html's rules is gone; it holds only a
  comment, and the build emits no page stylesheet for it.
- `static/charts.js`: heatmap squares and the legend carry the classes
  `l0`..`l4` and the theme fills them; the charts read `--chart-*` from
  `getComputedStyle(document.documentElement)` when drawn, set
  `Chart.defaults.color` and `.borderColor` from `--chart-text` and
  `--chart-grid`, and are destroyed and rebuilt on a
  `matchMedia('(prefers-color-scheme: dark)')` change.
- Tests: `web/test/theme.test.ts`, a new case in `web/test/dist.test.ts`,
  the router test `every_page_links_the_theme_stylesheet`, and the ignored
  `serve_for_screenshots` in `tests/web.rs`.
- `docs/design.md` "Web UI" and the usage-pages colour paragraph;
  CHANGELOG under Unreleased, Added.

## Decisions (and why)

### 1. One built file, found by name

The theme is a Vite entry, built with a content hash like every other
asset, and served from `/assets/` with the existing immutable caching.
Both kinds of page link the same URL, so a browser fetches it once.

- Svelte shells: importing `theme.css` from each page's script, or linking
  it from each HTML entry, made Vite merge it into the shared page chunk
  (`data-<hash>.css`), which the askama pages cannot name. Tried on this
  branch before choosing the separate entry; the plugin adds the link
  because Vite does not link a CSS entry from an HTML entry by itself.
- Askama pages: `build.rs` already walks `web-dist/`, so it also finds the
  theme's hashed name at compile time. A missing or doubled theme fails the
  cargo build, not a page at run time.

Ruled out:

- An unhashed `web/public/theme.css` (copied as is): it could not take the
  immutable cache header, and a changed theme would be served stale.
- A Rust-served `/static/theme-<version>.css` like `charts.js`: the Svelte
  shells are built by Vite, which would have to be told that URL, and the
  file would be outside the Vite build that the `web` check compares.
- A second stylesheet for shared rules beside a tokens-only theme: custom
  properties cannot be used inside a media query, so the breakpoints have
  to be written where the responsive rules are. One file holding tokens,
  shared rules and media queries is the only way "breakpoints from one
  stylesheet" holds. It also removes the base.html/app.css duplication the
  Svelte entry asked to keep in step.

### 2. Coordination with the port tasks (AB-167 to AB-171)

The theme is its own file. A port task that rebases onto this change and
adds `import "./app.css"` to a new entry still builds (app.css exists), and
its shell gets the theme link from the plugin with no change of its own.
A port task that edits base.html's old inline rules conflicts; the
resolution is to drop the inline rules. A table in a ported page needs
the wrapper `<div class="scroll-x">` around it (decision 4); a port task
that adds a table without it gets a table that widens the page at phone
widths. The vitest case "tables in the Svelte pages" fails for a `.svelte`
table without the wrapper, and `every_table_sits_in_a_scroll_box` fails for
a server-rendered one.

### 3. Dark palettes

Each meaning colour keeps its hue family, darkened as a background with
the text lightened (badges: red, green, amber, blue, grey; tags: amber,
red, orange-red). Workstream chips are dark with `#f2f2f2` text, rather
than light chips on a dark page, so ten bright chips do not dominate a dark
board. The heatmap ramp runs from a dark grey to a light teal, so a busier
day is brighter on the dark page. Chart series use the Okabe-Ito sky blue
and orange and a light purple, the same hue families as the light series.

Light chart text is `#666`, Chart.js's own default, which is what the
charts showed before this change (5.74:1 on white).

The badge always shows its word as well as its colour (unchanged,
`status_badge` in `src/web/mod.rs`).

Workstream palette separation, CIELAB delta E (computed from the theme's
values with a one-off script): light, any two chips at least 10.4 apart
(ws3/ws7) and at least 13.1 from any `--tag-*` (ws5/`--tag-p1`); dark,
11.4 (ws3/ws9) and 15.4 (ws5/`--tag-p1`). The light bounds are the ones
the AB-162 comment states.

### 4. Responsive layout

- Header: `flex-wrap: wrap`.
- Board: `repeat(auto-fit, minmax(180px, 1fr))`. With five columns and
  room for five it lays out as the old fixed five; narrower, it wraps; at
  a phone width it is one column.
- Tables: every table sits in `<div class="scroll-x">`
  (`overflow-x: auto; max-width: 100%`); the table itself stays
  `display: table; width: 100%` at every width. A table wider than the
  page (the overview's eleven columns need about 820 px) scrolls inside the
  box; a narrower one fills it. Chosen for every table (overview, board's
  workstream legend, `/usage`, `/activity`, the task page's attempts, usage
  and history tables): each is read across a row and compared down a
  column, which stacked rows lose. There are 13 tables in the askama
  templates and one each in `Inbox.svelte` and `Activity.svelte`.
- Event data cells (`pre.data`, `code.data`) break anywhere, so inside a
  scrolling table they have a 20em floor; without it their column shrank
  to one character and each activity row was hundreds of pixels tall
  (seen in the first 375 px screenshots).
- Heatmaps: `.heatmap` has `max-width: 100%`, `min-width: 0` and
  `overflow-x: auto`; the SVG keeps its drawn width and scrolls.
- Tap targets: below 760 px or on `(pointer: coarse)`, header links, links
  in table cells, card references and period links are `inline-flex` with
  `min-height` and `min-width` of 44 px. A workstream label link keeps its
  drawn size and gets an invisible `::after` hit area of at least 44 px.

Ruled out: `table { display: block; max-width: 100%; overflow-x: auto }`
below 1100 px (the first version, 57b074c). The browser sizes a
`display: block` table to its content, so a table narrower than the page
stopped filling it between 761 and 1100 px (the `/p/WEB` workstreams table
and the `/t/WEB-1` key/value and usage tables), and some browsers drop
table semantics for screen readers when `display` changes. Reopen only if
the wrapper markup becomes a maintenance cost the checks do not cover.
Cost accepted: every table needs the wrapper in the template or component,
including in the port tasks AB-167 to AB-171.

### 5. CSP

Unchanged. No page has an inline `<style>` any more, so `'unsafe-inline'`
in `style-src` is now needed only for a Svelte transition, which no page
uses; it can be dropped with the last port, as the Svelte entry says.

### 6. Build output

Vite's CSS minifier (Lightning CSS) rewrites `@media (max-width: …)` to the
range form `(width<=…)` and adds `--lightningcss-light`/`-dark` variables
for `color-scheme`. Both are supported by Vite 8's default browser target.
The router test matches the minified `@media (prefers-color-scheme:dark)`.

## Contrast ratios

WCAG 2.x contrast of every text-over-colour pair, measured by
`web/test/theme.test.ts` from the values in `theme.css` (it fails below
4.5:1). The lowest is 4.67:1 (light muted text on a board column),
unchanged from before. Badge borders, the heatmap ramp and the chart
series carry no text and are not in the table.

Light:

| Where | Text | Background | Ratio |
|---|---|---|---|
| body text on the page | --text #1d1d1f | --bg #fafafa | 16.12 |
| table cell, card, markdown | --text #1d1d1f | --surface #fff | 16.83 |
| table header | --text #1d1d1f | --surface-sunken #f0f0f0 | 14.77 |
| board column heading | --text #1d1d1f | --column-bg #eef0f3 | 14.74 |
| code block in markdown | --text #1d1d1f | --code-bg #f5f5f5 | 15.44 |
| muted note on the page | --muted #6b6b6b | --bg #fafafa | 5.11 |
| muted text in a cell or card | --muted #6b6b6b | --surface #fff | 5.33 |
| muted text in a board column | --muted #6b6b6b | --column-bg #eef0f3 | 4.67 |
| link on the page | --link #0b5cad | --bg #fafafa | 6.39 |
| link in a cell or card | --link #0b5cad | --surface #fff | 6.67 |
| header link | --header-text #fff | --header-bg #1d2733 | 15.11 |
| header read-only label | --header-muted #aab4bf | --header-bg #1d2733 | 7.19 |
| label tag | --text #1d1d1f | --tag-bg #e6eaf0 | 13.94 |
| proposed tag | --text #1d1d1f | --tag-proposed #fde7c6 | 13.96 |
| held tag | --text #1d1d1f | --tag-held #f8d4d4 | 12.31 |
| P0 tag | --text #1d1d1f | --tag-p0 #f8c4c4 | 10.97 |
| P1 tag | --text #1d1d1f | --tag-p1 #fbe0b4 | 13.16 |
| badge Needs you | --badge-needs-you-text #8a1c12 | --badge-needs-you-bg #fdecea | 8.14 |
| badge With lead (AB-173) | --badge-with-lead-text #3a2f8c | --badge-with-lead-bg #ecebfa | 9.07 |
| badge Moving | --badge-moving-text #1b5e20 | --badge-moving-bg #e8f5e9 | 7.00 |
| badge Waiting | --badge-waiting-text #7a4c00 | --badge-waiting-bg #fff4e0 | 6.73 |
| badge Ready | --badge-ready-text #0b4a8f | --badge-ready-bg #e7f0fb | 7.64 |
| badge Quiet and project statuses | --badge-quiet-text #4a4a4a | --badge-quiet-bg #ececec | 7.50 |
| workstream 0 | --ws-text #1d1d1f | --ws0 #c9daf8 | 11.92 |
| workstream 1 | --ws-text #1d1d1f | --ws1 #cdeac0 | 12.92 |
| workstream 2 | --ws-text #1d1d1f | --ws2 #fff08a | 14.49 |
| workstream 3 | --ws-text #1d1d1f | --ws3 #e8c2f0 | 10.74 |
| workstream 4 | --ws-text #1d1d1f | --ws4 #bdeeee | 13.33 |
| workstream 5 | --ws-text #1d1d1f | --ws5 #ffc8a0 | 11.24 |
| workstream 6 | --ws-text #1d1d1f | --ws6 #b8e8d0 | 12.42 |
| workstream 7 | --ws-text #1d1d1f | --ws7 #f9c0e0 | 10.93 |
| workstream 8 | --ws-text #1d1d1f | --ws8 #a8d8f0 | 11.02 |
| workstream 9 | --ws-text #1d1d1f | --ws9 #d0c8ee | 10.56 |
| heatmap labels | --heat-label #4a4a4a | --surface #fff | 8.86 |
| chart axis and legend text | --chart-text #666 | --surface #fff | 5.74 |

Dark:

| Where | Text | Background | Ratio |
|---|---|---|---|
| body text on the page | --text #e6e6e6 | --bg #121417 | 14.78 |
| table cell, card, markdown | --text #e6e6e6 | --surface #1b1e22 | 13.40 |
| table header | --text #e6e6e6 | --surface-sunken #25292e | 11.72 |
| board column heading | --text #e6e6e6 | --column-bg #16191c | 14.14 |
| code block in markdown | --text #e6e6e6 | --code-bg #24282d | 11.88 |
| muted note on the page | --muted #a3a8ae | --bg #121417 | 7.71 |
| muted text in a cell or card | --muted #a3a8ae | --surface #1b1e22 | 6.99 |
| muted text in a board column | --muted #a3a8ae | --column-bg #16191c | 7.37 |
| link on the page | --link #79b8ff | --bg #121417 | 8.89 |
| link in a cell or card | --link #79b8ff | --surface #1b1e22 | 8.06 |
| header link | --header-text #fff | --header-bg #0b0f14 | 19.22 |
| header read-only label | --header-muted #aab4bf | --header-bg #0b0f14 | 9.14 |
| label tag | --text #e6e6e6 | --tag-bg #2e343c | 10.06 |
| proposed tag | --text #e6e6e6 | --tag-proposed #4d3b1a | 8.60 |
| held tag | --text #e6e6e6 | --tag-held #4f2a2a | 9.91 |
| P0 tag | --text #e6e6e6 | --tag-p0 #5e2626 | 9.45 |
| P1 tag | --text #e6e6e6 | --tag-p1 #503b16 | 8.51 |
| badge Needs you | --badge-needs-you-text #ffb4a8 | --badge-needs-you-bg #3d1a17 | 9.09 |
| badge With lead (AB-173) | --badge-with-lead-text #bdb8ff | --badge-with-lead-bg #1f1c42 | 8.80 |
| badge Moving | --badge-moving-text #9be0a3 | --badge-moving-bg #15301a | 9.24 |
| badge Waiting | --badge-waiting-text #f5cf7a | --badge-waiting-bg #352707 | 9.75 |
| badge Ready | --badge-ready-text #9ccbff | --badge-ready-bg #132b45 | 8.50 |
| badge Quiet and project statuses | --badge-quiet-text #cfcfcf | --badge-quiet-bg #2a2a2a | 9.21 |
| workstream 0 | --ws-text #f2f2f2 | --ws0 #2d4a7a | 7.91 |
| workstream 1 | --ws-text #f2f2f2 | --ws1 #35552a | 7.55 |
| workstream 2 | --ws-text #f2f2f2 | --ws2 #5a5112 | 7.16 |
| workstream 3 | --ws-text #f2f2f2 | --ws3 #5a3366 | 8.93 |
| workstream 4 | --ws-text #f2f2f2 | --ws4 #1d5555 | 7.56 |
| workstream 5 | --ws-text #f2f2f2 | --ws5 #6e3c1a | 8.07 |
| workstream 6 | --ws-text #f2f2f2 | --ws6 #1e5a40 | 7.24 |
| workstream 7 | --ws-text #f2f2f2 | --ws7 #6a2d52 | 8.89 |
| workstream 8 | --ws-text #f2f2f2 | --ws8 #1b5170 | 7.63 |
| workstream 9 | --ws-text #f2f2f2 | --ws9 #463d6e | 8.71 |
| heatmap labels | --heat-label #b4b8bd | --surface #1b1e22 | 8.39 |
| chart axis and legend text | --chart-text #b4b8bd | --surface #1b1e22 | 8.39 |

## Tests

- `web/test/theme.test.ts`: `color-scheme: light dark` and both sets; every
  light colour token redefined in the dark set; the meaning tokens present
  (five badges × bg/text/border, `--ws0`..`--ws9`, `--heat-0`..`--heat-4`,
  `--chart-*`); every pair above at least 4.5:1 in each set; no hex colour
  in the theme's rules; no hex colour in any other `web/src` file
  (`.css`, `.svelte`, `.ts`, except generated types) or in
  `static/charts.js`; no `<style>` or `style=` in `templates/web/`.
- `web/test/dist.test.ts`: each built shell links `/assets/theme-*.css`
  once and as its first stylesheet.
- `every_page_links_the_theme_stylesheet` (router): every page in `PAGES`
  and `USAGE_PAGES`, and the 404 page, links `THEME_CSS_PATH` once and has
  no `<style>`; the stylesheet answers 200 with `text/css`, immutable
  caching, `color-scheme:light dark`, and the tokens in both the light set
  and the dark set.

Mutations, each applied, run and restored:

| Mutation | Fails |
|---|---|
| Dark `@media` block removed from `theme.css` | theme.test: "has a light and a dark set", "redefines every light colour", "4.5:1 in the dark set" |
| Dark `--ws3` lightened to `#9a73a6` | theme.test "4.5:1 in the dark set" |
| Dark `--badge-ready-bg` removed | theme.test "redefines every light colour", "4.5:1 in the dark set" |
| `color: #abc` added to `app.css` | theme.test `web/src/app.css` |
| A hex string added to `charts.js` | theme.test `crates/autobahn-server/static/charts.js` |
| `style=` on a heading in `usage.html` | theme.test `usage.html has no inline style` |
| `color: var(--muted)` added to the `th` rule (muted on sunken, about 2.6:1) | theme.test "every colour/background pair in its rules is in PAIRS" |
| `color: rgb(200 0 0)` added to `Inbox.svelte` | theme.test "no colour literal outside theme.css" |
| The `.scroll-x` wrapper removed from `Inbox.svelte` | theme.test "tables in the Svelte pages" |
| The `.scroll-x` wrapper removed from `project.html` | `every_table_sits_in_a_scroll_box` |
| The theme `<link>` removed from `base.html` | `every_page_links_the_theme_stylesheet` |
| `themeLink()` removed from the Vite plugins, rebuilt | dist.test "links the theme stylesheet first" for both shells; `every_page_links_the_theme_stylesheet` |

## Screenshots

Headless Chrome 158.0.8127.108 on the development Mac, driven over the DevTools
protocol (`Emulation.setEmulatedMedia` for `prefers-color-scheme`,
`Emulation.setDeviceMetricsOverride` for the width), against the router
started by `cargo test -p autobahn-server --test web serve_for_screenshots
-- --ignored --nocapture` (the usage world with ten workstreams on WEB, and
the badge world for every overview badge). The script is not committed.

Pages: `/` (badge world and usage world), `/inbox`, `/activity`, `/p/WEB`,
`/p/WEB/about`, `/t/WEB-1`, `/d/WEB/runbooks/deploy`, `/usage`. Every page
rendered in every run; none failed.

- Light and dark at 1280 and 375 px (36 images), checked by eye: dark pages
  have a dark background, surfaces, tables, board, badges, workstream chips,
  heatmaps and charts; the header wraps at 375 px; the board is one column;
  tables and heatmaps scroll inside their boxes.
- Round 2 (wrapper): `/p/WEB`, `/t/WEB-1`, `/`, `/usage`, `/inbox`,
  `/activity` in light and dark at 1024 and 375 px (24 renders, Chrome over
  the DevTools protocol, script not committed). At 1024 px every table is
  as wide as its `.scroll-x` box (977 of 977 px; `/inbox` 992 of 992), in
  both schemes. At 375 px the document has no horizontal scroll
  (`scrollWidth - clientWidth` is 0 in all 24) and wider tables are wider
  than their 344 px box (for example 801 px for the overview), so they
  scroll inside it. `/t/WEB-1` at 1024 px dark was checked by eye.
- Measured on each page at 360, 375, 600, 800, 1024 and 1280 px in both
  schemes (108 renders): `scrollWidth` equals `clientWidth` of the
  document in all of them, so no page scrolls sideways; at 375 and 360 px
  no header link, table-cell link, card reference or period link is under
  44 px tall; Chrome logged no CSP or other error.
- Light at 1280 px against main (4a32d8d) built and served the same way,
  compared with ImageMagick `compare -metric AE`: `/` (badge world, fixed
  clock) and `/p/WEB/about` are identical to the pixel. The other pages
  differ only in time-dependent text (the usage world uses the real clock,
  and the UTC date rolled over between the two servers starting: event
  times, ids, period dates and the per-day chart's bar position); checked
  on the diff images of `/activity`, `/p/WEB` and `/usage`.
- Chart redraw: on `/usage`, switching the emulated scheme without a reload
  changed the datasets from `#0072b2 #d55e00 #6a3d9a` (text `#666`) to
  `#56b4e9 #e69f00 #b294d9` (text `#b4b8bd`) and back.

Not checked: Safari and Firefox; a real phone; a screen reader on the
narrow tables.

## Verification

Run on the development Mac (macOS, Node 26.15.0) at a6d89ce plus this
entry:

- `cargo fmt --all -- --check`: clean.
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: clean.
- `cargo test --workspace --all-targets --locked`: exit 0, 863 passed,
  0 failed (`serve_for_screenshots` is ignored).
- `bash scripts/ci-web.sh`: exit 0; eslint, prettier, svelte-check,
  vitest (44 passed) and the build passed, and "web-dist matches the
  source".

## AB-173: the "With lead" badge colour

The overview badge "With lead" (review, failed attempt and expired lease
items; the lead session handles these, not the owner) has its own token
pair, `--badge-with-lead-*` in `web/src/theme.css`, in both sets, and a row
in `PAIRS` in `web/test/theme.test.ts`. Ratios are in the table above: 9.07
light, 8.80 dark.

Hue: indigo (about 245 degrees). Red, green, amber, blue and grey are the
other badges; the workstream chips, heatmap and chart series cover yellow,
orange, pink, cyan, mint, teal, sky blue, vermillion and a purple
(`--chart-lead` #6a3d9a, `--ws9` lavender). Every hue has some neighbour;
indigo was chosen because it sits between the ready badge's blue (about
212 degrees) and the chart purple (about 268 degrees), and the badge always
shows its word as well as its colour. I did not compute delta E against the
palette for this token.

Router test mutations (`overview_badges_name_the_rule_behind_them` in
`crates/autobahn-server/tests/web.rs`), each run against the test and each
made it fail: `review` moved into the Needs you list; `review`,
`failed_attempt` or `lease_expired` dropped from the With lead list;
`proposed` or `open_questions` dropped from the Needs you list; the With
lead rule placed before the Needs you rule; the With lead rule skipped when a
task is in progress; the With lead rule skipped when a task is blocked.
