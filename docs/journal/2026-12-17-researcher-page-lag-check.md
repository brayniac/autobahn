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

The per-category harvest almost never makes a multi-page list, so the check
almost never runs. The code is not changed.

The evidence below was read from the VM (`ssh autobahn`, read-only: logs
under `/var/lib/researcher/logs/` and `researcher.db` opened with
`mode=ro`). The VM runs researcher 0.9.5.

- Page size is 1300 records (`crates/researcher/tests/fixtures/oai/README.md`,
  "Page size"; the VM's 2026-12-11 log shows `cs` 2026-12-08 as pages of
  1300, 1300 and 618).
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
  These counts are approximate: a record revised later has moved to its new
  datestamp, and the count includes cross-lists.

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

The 2026-12-17 daily runs failed on HTTP 429 from OAI-PMH, not on this check.

## Ruled out

- Comparing the resumption token's expiry instead of `responseDate`, or
  restarting the list from the first page on a mismatch. Either is a change
  to code that ran on 0 of 200 category-days since the per-category harvest
  started, and would apply to about 4 of 9459 category-days in the past year.
  No real multi-page response with a stale first page from a per-category
  list exists to build a fixture from. Reopen when the reopen condition below
  holds.

## Reopen condition

Reopen if `harvest_subsets` records an error containing "later page", or if
a daily or backfill log shows `page stored` with `page=2` for a `cs:` subset
on an ordinary (not bulk re-datestamp) day. Busy `cs.LG` days reach 1246
records, so growth in `cs.LG` volume is the likely cause. Capture that
response as a fixture before changing `harvest_pages`.
