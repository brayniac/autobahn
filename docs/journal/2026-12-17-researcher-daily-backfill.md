---
status: shipped
opened: 2026-12-17
updated: 2026-12-17
task: AB-1241
branch: task/ab-1241
prs: []
commits: [f6ec08ea]
---

# researcher: daily.sh fills days an RSS run missed

Follow-up to [2026-12-17-researcher-rss-ingest.md](2026-12-17-researcher-rss-ingest.md)
(AB-1238) and [2026-12-17-researcher-atom-fallback.md](2026-12-17-researcher-atom-fallback.md)
(AB-1239).

## Goal

Since researcher 0.9.5, `crates/researcher/scripts/daily.sh` runs
`fetch --source rss`, and the RSS feed holds only the current announcement.
Before 0.9.5 each run harvested every unfinished day of the last `WINDOW_DAYS`
over OAI-PMH, so a day whose run failed was filled by the next run. Under RSS
it was never fetched; the operator had to run `fetch --from <day>` by hand.
Both daily runs of 2026-12-17 failed on OAI-PMH errors (task AB-1241), so
failed days do occur.

## What landed

- `plan::unharvested` (`crates/researcher/src/plan.rs`, `f6ec08ea`): the days
  in a range on which any set is `DayState::Missing` or
  `DayState::Incomplete` (no row, a row an aborted run wrote without trying
  the day, or a failed last attempt).
- `researcher missing --from <day> [--until <day>] [--set <set>]...`
  (`crates/researcher/src/main.rs`, `f6ec08ea`): prints those days one per
  line, oldest first. `--until` defaults to yesterday (UTC), `--set` to `cs`
  as for `fetch`. Reads only the database.
- `daily.sh` (`f6ec08ea`): after an RSS fetch only (not for
  `FETCH_SOURCE=auto|oai|atom`, `source = "atom"` or a stream instance), runs
  `missing ${SETS as --set} --from <BACKFILL_DAYS days ago> --until <yesterday>`
  and then `fetch --source auto ${SETS as --set} --from <day> --until <day>`
  for each day printed, before the judge. `BACKFILL_DAYS` defaults to 7 and
  `0` turns the step off. A failed backfill fetch logs
  `== backfill of <day> failed; <day> is still missing`; a failed `missing`
  logs `== missing failed; no backfill from <day>`. Neither changes the exit
  status.
- README "Daily run" and CHANGELOG (Unreleased, researcher 0.9.6).

## Decisions (and why)

- The script asks the database which days are missing, rather than running
  `fetch --source auto --from <N days ago>` every time. That fetch would
  re-request every non-final day in the range on every run, including the
  RSS-only days, which are `Unrefreshed` until a date-range fetch covers them:
  about 160 OAI-PMH requests a day with the defaults (the `fetch` doc comment
  in `main.rs` gives "4 days, about 160 requests"). With a separate check, a
  day with nothing missing sends no request to arXiv. It also lets the script
  test see whether a backfill fetch was made.
- "Missing" means no completed harvest (`Missing` or `Incomplete`), not
  "not final". An RSS-only day has a completed row and is not refetched.
  An RSS fetch whose Atom enrichment failed records `as_of = NULL`
  (`rss_fetch.rs`, `record_rss_harvest`), so that day is `Incomplete` and the
  backfill fetches it again over OAI-PMH, which gets the full metadata.
- Look back 7 days (`BACKFILL_DAYS`), through yesterday. Today is left out
  because the RSS fetch just covered it; if that fetch failed, today becomes
  yesterday for the next run. 7 days covers a host that was off over a long
  weekend. The worst case on a database with no harvest rows in the window is
  about 5 weekdays of `cs` at about 40 requests each (one per category,
  `main.rs` `fetch` doc comment: "for cs, 40 requests per day ... about 2.5
  minutes per day at the 3 s delay"), about 13 minutes before the judge runs.
  `WINDOW_DAYS` (60) would make that first run about 2.5 hours. These
  durations are from the doc comment, not measured in this change.
- Request cost on a normal day: zero to arXiv; one local `missing` call. A
  weekend or arXiv holiday has no RSS row, so it is listed once. Its OAI-PMH
  fetch requests the whole set's first page, finds no records and records
  the day complete after that one request (`main.rs` `fetch` doc comment);
  it is never listed again. So after each weekend the first run makes about
  2 extra requests (plus a ListSets request if the stored answer is over 24
  hours old). If OAI-PMH is unreachable, the Atom fallback fetches the
  weekend's submissions by `submittedDate`, a few pages.
- A day filled over the Atom fallback stays final when it is at least
  `--refresh-days` (3) old, as AB-1239 decided (`as_of = feed.updated`). It
  then has the v1 submissions of that day but no revisions of older papers
  and no deletions, and a later OAI-PMH fetch skips it. Not changed here
  because: a missing day is otherwise empty, so the Atom data is strictly
  more than before; making it non-final needs a provenance column on
  `harvests` or a different `as_of` (the AB-1239 entry's Left to do), and
  even non-final, this backfill would not revisit it, because it only
  fetches days with no completed harvest. Reopen when `harvests` records the
  source of a harvest.
- A failed backfill does not fail the run. The judge and the digest run
  regardless of fetch results already; the backfill also leaves `status`
  alone, so a run whose RSS fetch worked exits 0. The day stays missing and
  is tried again by each run until it is older than `BACKFILL_DAYS`.
- Each missing day is a separate `fetch --from D --until D`. One range from
  the oldest to the newest missing day would also refetch the non-final
  days between them.

## Ruled out

- Refetching RSS-only days once they are old enough to become final, so the
  heatmaps stop showing `harvest pending` and the default `stats` range
  advances (the second effect named in AB-1241). Costs about 40 OAI-PMH
  requests every weekday for `cs`, against OAI-PMH, whose outages are why the
  RSS default exists. Not in this change. Reopen if the owner wants those
  days final; the change would be `missing` also listing `Unrefreshed` days
  at least `--refresh-days` old.
- Backfilling the whole `WINDOW_DAYS` (60). See the cost under Decisions.
  Reopen if gaps older than a week turn up in practice.

## Verification

- Mutation checks, each seen red and restored:
  1. `daily.sh`: `backfill=1` removed (no backfill step) -> the
     "past weekday missing" case and the RSS-default cases fail.
  2. `daily.sh`: missing days listed but not fetched (`for day in ; do`) ->
     "a past weekday missing from harvests is fetched after RSS", "each
     missing day is fetched with SETS" and "a failed backfill still judges"
     fail.
  3. `daily.sh`: a backfill fetch even with nothing missing -> "with no day
     missing, no backfill fetch" fails.
  4. `daily.sh`: a failed backfill sets `status=1` -> "a failed backfill
     still judges and digests, logs the day, exits 0" fails.
  5. `daily.sh`: the `still missing` log line removed -> the same case fails
     on the log check.
  6. `plan.rs`: `unharvested` using `day_state(row, 3).needs_harvest()`
     (listing unrefreshed days too) ->
     `plan::tests::unharvested_lists_missing_and_incomplete_days_of_any_set`
     and `tests/missing.rs` fail. A first attempt at this mutation (adding
     `Unrefreshed` to the `matches!`) was vacuous, since `day_state(row, 0)`
     never returns `Unrefreshed`.
- Gates: `cargo fmt --all -- --check`, `cargo clippy --locked --workspace
  --all-targets -- -D warnings`, `cargo test --locked -p researcher` and
  `bash crates/researcher/tests/scripts.sh`.

## Left to do

- The RSS rows are keyed by announcement day (`rss_fetch.rs`,
  `announce_day`) and OAI-PMH rows by datestamp day. I did not check whether
  arXiv's datestamp for a paper equals its RSS announcement day. If they
  differ, some days look missing once and are fetched once over OAI-PMH;
  the cost does not repeat.
