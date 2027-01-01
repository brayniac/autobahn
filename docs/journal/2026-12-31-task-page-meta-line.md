---
status: shipped
opened: 2026-12-31
updated: 2027-01-01
task: AB-4427
branch: task/ab-4427
prs: []
---
# The task page's meta line and one-line usage

## Goal

Task W8 of `docs/web-ui-redesign.md` section 7: section 4.5 items 2 and 3.
The metadata table of `/t/{ref}` becomes one line with its times as ages
(rule L5), and the Usage section becomes one summary line with its tables
and note in a closed `<details>` (rules L1 and L3). PR #323 added the age
helpers and tested only the helpers; this task tests them on the page.

## What shipped

- `crates/autobahn-server/templates/web/task.html`: the Created by /
  Updated / Workstream / Assignee / Lease table is one `<p class="muted">`
  line, `created by alice 3 d ago · updated 26 h ago · ws obs · assignee
  alice/pi · lease alice/pi, expires in 20 min`, each time a `<time
  datetime title>`; optional parts drop out when absent. The Usage section
  (now `id="usage"`) shows `usage_summary`, a link to the attempts and one
  to `/usage?project=KEY`, then a closed `<details class="method">` with
  the per-kind table and the counting note. The Rounds / Accepted table is
  gone; both facts are in the summary.
- `usage_summary(rounds, accepted, &UsageTotals)` in
  `crates/autobahn-server/src/web/mod.rs`: "2 rounds · $4.50 (1 of 2
  records costed)", ", accepted" after the rounds, "no usage recorded" with
  no records, "cost unknown (N records)" with records and no cost. Unit
  test `usage_summary_reads_rounds_and_cost`.
- `crates/autobahn-server/tests/web.rs`:
  `task_page_meta_line_reads_ages_and_lease_expiry`, on a manual clock: a
  task created three days before it is claimed for 30 minutes reads
  "created by alice ... 3 d ago" and "expires ... in 30 min"; two hours on,
  before any sweep, "expired ... 1 h ago"; the instant is the `datetime`
  and `title` each time. It also pins the "updated" age, the workstream and
  the assignee, the summary line, and that the table and note are inside
  the `<details class="method">`. Updated:
  `task_page_renders_markdown_and_escapes_raw_html` (no "Rounds"),
  `task_page_shows_usage_per_attempt` (the new link texts, a summary with
  costs, and the held tag) and `every_table_sits_in_a_scroll_box` (floor
  5 -> 3 tables, as the task page lost two).

## Decisions

- The workstream stays in the meta line ("ws obs") although the header
  already has its tag, because the design's item 2 lists it; the old table
  had the same repeat. Reopen if the header tag is judged enough.
- "1 round" is singular, unlike `rel_age`'s units, which never pluralise
  so that a column reads evenly; this is one line, not a column.
- The meta line uses the existing `muted` class; there is no `meta` class in
  `web/src/theme.css`, so no CSS or `web-dist/` change was needed.

## Ruled out

- Keeping the Rounds / Accepted table inside the `<details>`: the summary
  line already says both. Reopen if a reader needs accepted spelled out
  when false.

## Verification

On 2026-12-31: `cargo test --locked -p autobahn-server --no-fail-fast`
passed (`tests/web.rs` 100 passed, 1 ignored). `bash scripts/ci-web.sh`
passed: eslint, prettier, svelte-check, vitest, vite build and "web-dist
matches the source" (no rebuild needed; no Svelte source changed).
