---
status: no-go
opened: 2026-12-17
updated: 2026-12-17
task: AB-570
branch: task/ab-570
prs: []
---

# researcher: the cross-page `responseDate` check left unchanged

## Goal

`Harvester::harvest_slot` (`crates/researcher/src/harvest.rs`) fails a day
with "a later page was generated N s after an earlier one (limit 300 s)" when
a later page of one `ListRecords` list has a `responseDate` more than
`MAX_PAGE_LAG` (5 minutes) after an earlier page's. The task reports `cs`
2026-12-08 to 2026-12-11 failing on the VM in December 2026, with gaps of
14,487 s and 44,368 s, and each day completing on a later run. The task
(AB-570) asked whether the per-category harvest still makes multi-page lists,
and if so whether the check should compare something else or restart the list
instead of failing the day.

## Finding

The per-category harvest rarely makes a multi-page list, so the check rarely
runs. The code is not changed.

The evidence below was read from the VM, read-only: logs under
`/var/lib/researcher/logs/` and `researcher.db` opened with `mode=ro`. The VM
runs researcher 0.9.5.

- Page size is 1300 records (`crates/researcher/tests/fixtures/oai/README.md`,
  "Page size"; the VM's 2026-12-11 log shows `cs` 2026-12-08 as pages of
  1300, 1300 and 618). arXiv's server sets it: `first_page_query` sends only
  `verb`, `metadataPrefix`, `set`, `from` and `until`, and OAI-PMH has no
  page-size argument. It was observed on the whole `cs` set only; no subset
  list has passed 868 records, so the subset page size is not observed.
- The whole-set request made before the subsets (`first_page_if_empty` in
  `harvest.rs`) reads only the first page and never follows a resumption
  token, so it cannot reach the check, which is in `harvest_slot`.
- The daily logs (2026-12-11 to 2026-12-17) hold two "later page" failures,
  `cs` 2026-12-10 in the 2026-12-11 run and `cs` 2026-12-11 in the second
  2026-12-12 run. Both were whole-set harvests (`set_spec="cs"`). Those two
  logs are the only ones with a `page=2` or later: 10 such lines in total.
- From 2026-12-13, when the VM started harvesting `cs` as its subsets
  (`harvest_subsets`, schema version 10), the daily logs store 397 pages, all
  `page=1`. `harvest_subsets` holds 200 category-days (2026-12-10 to
  2026-12-16); the largest has 868 records (`cs:cs:LG` 2026-12-15), none has
  an error, and none mentions "later page".
- To estimate how often a category-day exceeds one page, the stored papers
  were counted by datestamp day and category, over every `cs.*` category of
  every paper with a datestamp from 2025-12-17 on (9459 category-days). 4
  exceed 1300, all on two days: `cs.NA` and `cs.SY` on 2026-06-03 and
  2026-06-04 (the whole of `cs` had 19,863 records on 2026-06-04, a bulk
  re-datestamp). The largest ordinary day is `cs.LG` 2026-09-29 with 1246.
  These counts are lower bounds on the list a daily run sees: a record
  revised later has moved to its new datestamp. Recent subsets stored more
  than the current count (`cs:cs:LG` 2026-12-15: 868 stored, 857 now). For
  `cs.LG` 2026-09-29, 164 papers submitted from 2026-09-26T00:00 to
  2026-09-28T12:00 UTC now carry datestamps after 2026-10-01, so that list was
  probably near 1400 records, two pages, when it was a day old. Per-category
  lists of two pages are therefore rare but not limited to bulk days.

First pages are often stale. On 2026-12-13, 72 of 80 stored pages warned
"generated more than 6 hours before the request" (pages for 2026-12-10 dated
2026-12-11, and for 2026-12-11 dated 2026-12-12). On 2026-12-14 none did, on
2026-12-15 2 of 80, on 2026-12-16 6 of 120. Because these lists had one page,
the stale page completed the day; `as_of` records its `responseDate`.

The "later page" error is an `anyhow` error from `bail!`, not
`Unreachable`, so the Atom fallback (AB-1239, `atom_fetch.rs`) does not apply
to it. The AB-1241 backfill in `crates/researcher/scripts/daily.sh` runs
`fetch --source oai` per missed day and stops at the first failure, so a day
failed by this check would hold the backfill at that day until a run
completes it.

The two OAI-PMH runs on 2026-12-17 (14:00 and 15:39 UTC) ended on HTTP 429
to the whole-`cs` first page that is requested before the subsets, not on
this check; the 18:59 UTC RSS run completed.

## Ruled out

- Comparing the resumption token's expiry instead of `responseDate`, or
  restarting the list from the first page on a mismatch. Either is a change
  to code that ran on 0 of 200 category-days since the per-category harvest
  started. Over the past year it would have applied to a few category-days
  (4 of 9459 by current datestamps, a lower bound; see above). No real
  multi-page response with a stale first page from a per-category list
  exists to build a fixture from. Reopen when the reopen condition below
  holds.

## Reopen condition

Reopen if `select subset, day, records from harvest_subsets where records >
1300` returns a row (a completed multi-page subset list), or if a daily or
backfill log has `day failed` with "later page", or `page stored` with
`set_spec="cs:` and a page above 1. An error in `harvest_subsets` is not a
reliable signal: `put_harvest` replaces it when a later run completes the
day. Busy `cs.LG` days likely reach two pages already, so growth in `cs.LG`
volume makes this more frequent. Capture such a response as a fixture before
changing `harvest_pages`.

## Left to do

Nothing; see Reopen condition.
