---
status: shipped
opened: 2026-12-31
updated: 2026-12-31
task: AB-4426
branch: task/ab-4426
prs: []
---
# /usage as the spend page; the project page's usage as one line

## Goal

Task W5 of `docs/web-ui-redesign.md` section 7 (design AB-3999, PR #323):
sections 4.7 items 1-4 and 4.2 item 6. `/usage` gains the heatmaps, one
closed method `<details>` holding every note on how its figures are
counted, and a `?project=KEY` filter; the usage section of `/p/{KEY}`
becomes one line linking to `/usage?project=KEY` (layout rules L1, L3 and
L7). The heatmaps stay on `/` until W2 removes them.

## Done

- `crates/autobahn-server/src/web/usage.rs`: `UsageQuery` (`days`,
  `project`); `usage_data` resolves `?project=` with `Hidden::project`
  (a former key resolves to the current one; a hidden project answers as
  not found), so a missing, hidden or malformed key becomes
  `project_note` (`no project with key "NOPES"`) over an empty project
  list. `UsageData` gains `heatmaps`, `project_filter`, `project_note`,
  `project_clear_href`, `project_keys`, `period_links` and `json_href`;
  the period and JSON links keep a known key only. `UsageLine` and
  `usage_line` build the project page's line from one
  `usage_in_period` call, where the page used to build the full report and
  a 365-day heatmap.
- `crates/autobahn-server/src/web/app.rs`, `web/src/lib/types/api.ts`:
  `ProjectData.usage` is a `UsageLine`; `heatmaps` is gone from it.
  `crates/autobahn-server/src/web/mod.rs`: the project page builds the
  line; its `?days=` sets the line and the pipeline's done window, and
  `period_links` are as before.
- `web/src/pages/Usage.svelte`: the method `<details>` under the H1 (cost
  note, not covered, unattributed lead, task spend, the coverage
  footnote, the heatmap legend, the scorecard's method); the project
  select and the `project: KEY ✕` clear link; the note for an unknown
  key; the sections in the order By project, Per day, heatmaps,
  Breakdown, Scorecard. `web/src/lib/UsageTables.svelte` and
  `web/src/lib/Scorecard.svelte` lost their own notes (only `/usage` uses
  them now). By-project and Top-tasks cells show the dollar value with
  the coverage as `title` (`costOnly`, `coverage` in
  `web/src/lib/format.ts`); By model keeps `4.00 (1/2)`, which section 4.7
  item 3 does not name.
- `web/src/pages/Project.svelte`: the usage section is one `<p>` with one
  link (`Spend 30 d: $153.70 · 41 attempts · 3 reviews · 6 lead windows`,
  the coverage as its title). The period links moved from the usage
  section to a line under the pipeline's done count.
- Tests: `crates/autobahn-server/tests/web.rs`
  `usage_page_narrows_to_one_project`,
  `usage_page_notes_an_unknown_project` (unknown, hidden and malformed
  keys), `project_page_has_a_usage_line_over_the_whole_project`, and
  `/usage?project=WEB` added to the hidden-project, host, CSP, theme and
  scroll-box sweeps; `web/test/usage.test.ts` (one closed details holding
  each method text exactly once, section order, heatmaps with and without
  the filter, coverage titles, the filter link, the unknown-key note, the
  select's navigation); `web/test/project.test.ts` (one line, one link).

- Review fixes (second pass, AB-4426): the method `<details>` no longer
  repeats the scorecard note's sentence on unreviewed attempts (it says
  only what "few" means) and says what `4.00 (1/2)` in By kind and By
  model means; `web/test/usage.test.ts` uses the real `COST_NOTE` and
  `SCORECARD_NOTE` texts, so a repeated sentence fails it (it failed on
  the old page), and checks that a fully costed cell has no title. A
  long `?project=` echo wraps (`web/src/app.css`). README, `docs/design.md`
  and rule L7 of `docs/web-ui-redesign.md` describe the new pages; the
  task page links the project's spend to `/usage?project=KEY` only. Router
  tests: `usage_page_narrows_to_one_project` records an OPS attempt so an
  unfiltered scorecard would fail it; a repeated `project` answers 400;
  the task page's link.

## Decisions

- The filter form navigates in script, like the research pages'
  (`web/src/pages/ResearchPapers.svelte`): the CSP has
  `form-action 'none'` (`crates/autobahn-server/src/web/mod.rs`, `CSP`),
  so a plain GET submit, as L7 describes it, is blocked.
- An unknown key lists no project rather than every project, as an
  unknown `?state=` empties the board: the page must not show figures
  under a filter that names something else.
- `/p/{KEY}/usage.json` is kept, unchanged: it is a documented endpoint,
  and `docs/pipeline.md` task 6 (AB-4048) plans `by_stage` and `by_actor`
  on it.
- The project page's period links stay, under the pipeline's done count:
  that count reads the same `?days=` (AB-4045;
  `crates/autobahn-server/tests/web_pipeline.rs` pins the links), and in
  the usage section they would make it more than one line. On the board
  they are in the data and not shown, since the board has no done count.

## Ruled out

- Dropping `period_links` from `/p/{KEY}`: the pipeline's done count
  would lose its period selector. Reopen if the done count gets a
  selector of its own.

## Left to do

- W2 removes the heatmaps and their method `<details>` from `/`.
- AB-4048 (usage by stage, `docs/pipeline.md` task 6) comes second, so it
  shows its figures on `/usage?project=KEY`, not on `/p/{KEY}`.

## Verification

On 2026-12-31, after the review fixes: `cargo test --locked -p
autobahn-server` passes (every binary; `--test web` 96 passed, 1 ignored),
and `bash scripts/ci-web.sh` exits 0 (eslint, prettier, svelte-check, 278
vitest tests, "web-dist matches the source"). The old method text fails
the new vitest fixture ("left out of the rates" twice); a scorecard over
every project fails `usage_page_narrows_to_one_project`; a `coverage()`
that titles a fully costed cell fails the new vitest case. In headless
Chromium at 1,024 px, a 3,000-character unknown key leaves the page 1,009
px wide, against 29,934 px without the wrap rule.
