---
status: shipped
opened: 2027-01-01
updated: 2027-01-01
task: AB-4430
branch: task/ab-4430
prs: []
---
# /activity as a feed: summaries, windows, ?project=, day groups, activations

## Goal

Task W6 of `docs/web-ui-redesign.md` section 7 (design AB-3999, PR #323):
section 4.6 items 1-6 and 4.2 item 7. `/activity` shows each event's
summary from `event_summary` (W4, AB-4425, PR #354) with the JSON in a
`<details>` (rule L6), times as ages (L5), day headings, window links, a
`?project=` filter form (L7) and the recent memory activations; the project
page shows its last 5 events the same way and links
`/activity?project=KEY`.

## Done

- `crates/autobahn-server/src/web/mod.rs`: `ActivityQ` gains `project`.
  `activity_data` resolves it with `usage::project_sel` (made
  `pub(super)` in `web/usage.rs`), the resolver `/usage` uses since
  AB-4426: any case, a former key resolves to the current one, a hidden or
  unknown key becomes `project_note` (`no project with key "NOPES"`) over
  an empty project list, so no event is read. `ACTIVITY_WINDOWS` gives the
  five window links, which keep a known key only. `day_heading` labels
  each item `Today`, `Yesterday` or `YYYY-MM-DD` by UTC day; `feed_item`
  adds it and `at_age` (`rel_age`); `day_heading_tests` pins the
  midnight cases.
- `memory_activation_rows` is the overview's activation code moved into
  one function, so `/` and `/activity` list the same rows under the same
  hidden-project rules. Under `?project=KEY` the activity page keeps only
  activations whose `project` is KEY; under an unknown key, none.
- The project page takes the first `PROJECT_EVENTS` (5) of the brief's 20
  `recent_events`, adds `at_age`, and sets `activity_href`.
- `crates/autobahn-server/src/web/app.rs`, `web/src/lib/types/api.ts`:
  `ActivityData` gains `window_links` (`WindowLink`), `project_filter`,
  `project_note`, `project_clear_href`, `project_keys` and
  `memory_activations`; `ActivityItem` gains `at_age` and `day`;
  `EventRow` gains `at_age`; `ProjectData` gains `activity_href`.
- `web/src/pages/Activity.svelte`: the filter form (same pattern as
  `Usage.svelte`: `onsubmit` navigates, since the CSP blocks a plain
  submit), the window line in the period-links pattern, the overflow notes,
  one `<h2>` and table per day, the Detail cell as the summary (the kind as
  its `title`) with the JSON in `<details class="event-data">` as on the
  task page; a handoff keeps its title and left-to-do lines. The Event
  column is gone: the kind is the `title` and the `<details>` summary.
  Then "Recent memory activations", `None.` when empty (L8).
- `web/src/pages/Project.svelte`: Recent activity is When (age), Who,
  About, Detail (summary + `<details>`), then `All activity for KEY`.
- Tests: `crates/autobahn-server/tests/web.rs`
  `activity_items_carry_an_age_and_a_day`, `activity_offers_window_links`,
  `activity_filters_on_project`, `activity_notes_an_unknown_project`
  (unknown, hidden and malformed keys),
  `project_page_lists_the_last_five_events`, and `/activity` checks added
  to the overview's memory activation test (unfiltered rows equal the
  overview's, `?project=WEB` keeps WEB's, an unknown key none, all expire
  after 14 days); `web/test/activity.test.ts` (rewritten) and
  `web/test/project.test.ts`.

## Decisions

- Day headings are computed on the server, per item, not grouped there:
  the server has the clock the ages use, and `items` stays a flat list for
  JSON readers. The page groups adjacent items of one day. Days are UTC,
  as every `ts::fmt` time is. Reopen if the owner wants local days; that
  needs the page to compute them from `at`.
- Under `?project=KEY`, activations of customer, repository and user scope
  are left out, though they may apply to the project: the filter says "only
  this project", and which customer or repository rules reach a project is
  not what the row records. Reopen if the filtered page should show them.
- `?hours=` that is not a number still answers 400, as before
  (`activity_hours_that_are_not_a_number_are_refused`); only `?project=`
  is lenient, as on `/usage`.
- The activations stay on `/` too: W2 removes them from there
  (`docs/web-ui-redesign.md` section 7).

## Ruled out

- Collapsing a task's adjacent created and claimed rows: section 4.6 leaves
  it unspecified, with its own reopen condition.

## Left to do

Nothing for this task. W2 can now drop the activation table from `/`.
