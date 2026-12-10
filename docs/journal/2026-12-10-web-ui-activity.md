---
status: shipped
opened: 2026-12-10
updated: 2026-12-10
task: AB-166
branch: task/ab-166
prs: []
---
# Web UI: `/activity` on the Svelte app

## Goal

Port `/activity` to the Svelte app, the second page of the migration in
[the Svelte entry](2026-12-10-web-ui-svelte.md) (decision 9). Same URL, same
`?hours=` handling, same status codes, same content; add `/activity.json`;
delete `templates/web/activity.html`.

## What shipped

- `crates/autobahn-server/src/web/app.rs`: `ActivityData` and `ActivityItem`
  (serde, ts-rs in tests), added to `bindings()`. `web/src/lib/types/api.ts`
  is regenerated.
- `crates/autobahn-server/src/web/mod.rs`: `activity_data(svc, ui, hours)`
  holds what the askama handler did (hidden projects filtered from the
  project list and again from the events, the 20-page by 1000-event read, the
  1000-event cap, the `dropped_older` and `stopped_at` notices, the
  clamp of `?hours=` to 1..=720). `activity` serves it through `app::shell`;
  `activity_json` serves it at `/activity.json`. `ActivityPage`, `FeedItem`
  and `templates/web/activity.html` are gone.
- `web/activity.html`, `web/src/activity.ts`, `web/src/pages/Activity.svelte`,
  the `activity` entry in `vite.config.ts`, and the rebuilt `web-dist/`.
- `ActivityData` carries what the template read: `hours`, `dropped_older`,
  `stopped_at`, `events_read_max` (20,000), `limit` (1000) and `items`. The
  template's text is the component's text; the numbers in the notices come
  from the data, not from constants in the component.

## Decisions

- `/activity.json` takes `?hours=` like the page, so the two cannot differ for
  the same query (router test `activity_json_carries_the_page_data`).
- `hours` in the data is the clamped value, as the page showed it.
- Items have no key in the `{#each}` other than their index: events have no id
  in `CatchUpEvent` that the page exposes, and the list is not edited.
- A non-integer `?hours=` answers 400, as before (axum's `Query` rejection);
  a router test pins it so the port does not change it.

## Ruled out

Adding the event id to the JSON for a keyed each. Nothing reorders or edits
the list; reopen if the page gains client-side updates.

## Verification

Mutations, each applied, run, and restored:

| Mutation | Fails |
|---|---|
| The project-list filter removed from `activity_data` | `hidden_events_do_not_use_the_activity_budget` (1001 hidden events newer than the visible ones fill the 1000-event budget and raise the `dropped_older` notice). Removing the event filter alone fails nothing, because `catch_up` already scopes events by project; it stays as defence in depth. |
| `.clamp(1, MAX_ACTIVITY_HOURS)` removed | `activity_hours_default_and_clamp` |
| `dropped_older = true` removed | `activity_says_when_it_drops_older_events` |
| `stopped_at = …` removed | `activity_says_when_it_stops_before_the_newest_events` |
| `events_read_max` set to 5 | `activity_page_is_the_catch_up_feed`, `activity_says_when_it_stops_before_the_newest_events` |
| `/activity.json` route removed | `activity_json_carries_the_page_data`, `activity_json_refuses_a_disallowed_host_and_writes`, `activity_hours_default_and_clamp`, `activity_hours_bound_the_window`, `a_task_title_with_html_reaches_the_activity_escaped`, `an_exclusion_survives_a_project_rename` |
| `{@html e.task_title}` in `Activity.svelte` | eslint `svelte/no-at-html-tags`; vitest "renders HTML in titles and notes as text" |
| `{#if data.stopped_at !== null}` replaced by `{#if false}` | vitest "says when the read stopped before the newest events" |
| `{:else if data.dropped_older}` replaced by `{:else if false}` | vitest "says when the window was cut to the newest events" |
| The handoff's left-to-do `<pre>` removed | vitest "shows a handoff's title and left to do instead of the data" |
| Task link `href={e.task}` instead of `taskHref(e.task)` | vitest "lists events with project and task links and the data cell"; eslint (unused import) |
| `{#if data.items.length === 0}` replaced by `{#if false}` | vitest "says when there is no activity" |

The host check, the CSP and the non-GET refusal are the existing
`a_disallowed_host_is_refused_on_every_page`,
`pages_carry_a_content_security_policy` and
`pages_take_no_writes_and_the_api_still_needs_a_token`, which iterate `PAGES`
(`/activity` is in it) and are not changed here; the JSON endpoint's host and
write checks are `activity_json_refuses_a_disallowed_host_and_writes`.
