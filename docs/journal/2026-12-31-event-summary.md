---
status: shipped
opened: 2026-12-31
updated: 2026-12-31
task: AB-4425
branch: task/ab-4425
prs: []
---
# One event-summary function, and a readable task history

## Goal

Task W4 of `docs/web-ui-redesign.md` section 7 (rule L6): one server-side
`event_summary(kind, &data) -> String` giving a line in words for every event
kind the server records, read by the task page's History, `/activity` and the
project page's recent events, so the three cannot drift. W6, which depends
on this task, renders it on `/activity` and `/p/{key}`; this task exposes it.

## What shipped

- `crates/autobahn-server/src/event_summary.rs`: `event_summary` and a
  table test, `every_recorded_kind_has_its_summary`, with one case per kind
  (data shaped as its recorder writes it) and the fallback for an unknown
  kind, which reads as its name in words (`widget_frobbed` → "widget
  frobbed"). `missing_fields_never_print_json` checks that null, empty and
  oddly typed data still give a line with no JSON.
- The kinds were checked against the recorders on 2026-12-31: the
  `Service::record`/`record_by` callers under `src/service/`, the memory
  `record` in `service/memories.rs` (and `memory_admin.rs`), the
  `task_claimed`/`lease_renewed` choice in `service/tasks.rs` and the
  `lead_claimed`/`lead_forced` choice in `service/leads.rs`. The list is the
  47 kinds of the design's section 7; no kind was added or gone.
- `/t/{ref}` History (`templates/web/task.html`): columns When, Who, Event.
  The Event cell is the summary (the kind as its `title`), then, when the
  event has data, a `<details>` whose `<summary>` is the kind and whose body
  is the clipped JSON. The Data column is gone.
- `summary` on `ActivityItem` (`/activity.json`, `/activity`) and `EventRow`
  (`/p/{key}` data) in `src/web/app.rs`; `web/src/lib/types/api.ts`
  regenerated. The Svelte pages do not render it yet (W6).
- Tests in `crates/autobahn-server/tests/web.rs`:
  `task_history_shows_summaries_and_keeps_json_in_details` (no `{` or `[`
  in History once every `<details>` is removed) and
  `activity_and_project_events_carry_the_summary`.

## Decisions

- Free text an actor wrote (a progress note, a reason, a doc message, an
  alert text) is quoted, cut to its first line and 80 characters
  (`TEXT_CHARS`), so a line stays one line. The stored event keeps the full
  text; the pages show its JSON cut at 200 characters.
- A field that is missing or of an unexpected type is left out of the line
  rather than printed; an object or array is never rendered. So an older
  event with fewer fields still reads.
- `handoff_written` summarises as "handoff written by <model>"; the
  activity feed's handoff title and left-to-do rendering is unchanged
  (`feed_item` in `src/web/mod.rs` still fills `handoff_title` and
  `left_to_do`).
- `task_updated` lists its changed fields in a fixed order (reproposed,
  declined, state, priority, blocked_on, workstream, then text fields,
  assignee, forced lease), with any other key as "<key> changed", so a key
  added later is named, not dropped.
- The function lives at the crate root (`autobahn_server::event_summary`),
  not under `web/`, as the design asks for it in the server and a later API
  or MCP reader may use it.

## Ruled out

- Summaries in the Svelte app: the design (L6) wants one function in the
  server feeding every page. Reopen if the JSON endpoints stop carrying it.

## Left to do

- W6 renders `summary` on `/activity` and the project page's recent events.
- A new event kind needs its own arm in `event_summary` and a row in the
  table test; until then it reads as its name in words.

## Verification

On 2026-12-31, on a host at load average about 200:
`cargo test --locked -p autobahn-server` passed (exit 0, no failed target;
`tests/web.rs` 96 passed, 1 ignored). `bash scripts/ci-web.sh` passed:
eslint, prettier, svelte-check (0 errors), vitest (268 tests) and
"web-dist matches the source"; `web-dist/` needed no rebuild, as only the
TypeScript types changed.
