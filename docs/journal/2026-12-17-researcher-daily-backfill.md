---
status: shipped
opened: 2026-12-17
updated: 2026-12-17
task: AB-1241
branch: task/ab-1241
prs: []
commits: [f6ec08ea, 1723a029]
---

# researcher: daily.sh fills days an RSS run missed

Follow-up to
[2026-12-17-researcher-rss-ingest.md](2026-12-17-researcher-rss-ingest.md)
(AB-1238) and
[2026-12-17-researcher-atom-fallback.md](2026-12-17-researcher-atom-fallback.md)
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
- `daily.sh` (`f6ec08ea`, changed in `1723a029`): after an RSS fetch only
  (not for `FETCH_SOURCE=auto|oai|atom`, `source = "atom"` or a stream
  instance), runs
  `missing ${SETS as --set} --from <BACKFILL_DAYS days ago> --until <yesterday>`
  and then `fetch --source oai ${SETS as --set} --from <day> --until <day>`
  for each day printed, oldest first, before the judge. `BACKFILL_DAYS`
  defaults to 7 and `0` turns the step off. The loop stops at the first
  failed fetch and logs `== backfill of <day> failed; <day> is still missing`
  and, if days were left, `== backfill stopped; not tried, still missing:
  <days>`. A failed `missing` logs `== missing failed; no backfill from
  <day>`. None of these changes the exit status. With the backfill on, a
  `SETS` entry that is not an OAI-PMH set spec makes the script exit 1
  before any command.
- README "Daily run" and CHANGELOG (Unreleased, researcher 0.9.6).

## Decisions (and why)

- The script asks the database which days are missing, rather than running
  `fetch --source oai --from <N days ago>` every time. That fetch would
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
- An RSS announcement day and an OAI-PMH datestamp day are the same day, so
  an RSS row and an OAI-PMH row for day D cover the same papers. Evidence:
  `crates/researcher/tests/fixtures/oai/README.md` ("What does `datestamp`
  mean?": of the `cs` records with datestamp 2026-12-03, the v1-only ones
  were submitted 2026-12-02 or earlier, which is the announcement of
  2026-12-03) and the `stats` doc comment in `main.rs` ("a paper submitted
  on day D gets datestamp D+1 or later"). Atom's `submittedDate` is the day
  that differs: it is one day or more before the announcement.
- The backfill uses `fetch --source oai`, not `--source auto` (lead
  decision, 2026-12-17). A one-day `--source auto` fetch falls back to Atom
  when OAI-PMH is unreachable. Atom selects papers by `submittedDate`, so a
  fetch of day D stores the papers submitted on D, which are announced on
  D+1 or later, and records D complete; `missing` would then never list D
  again, and D's announced papers would only arrive with D+1's. The review
  of `f6ec08ea` reproduced this against a mock. With `--source oai` a day
  stays missing while OAI-PMH is down, and each run tries it again until
  it is older than `BACKFILL_DAYS`; the log names it each time.
- The loop stops at the first failed backfill fetch (`1723a029`). Each day
  is its own `fetch` process, and each process that finds OAI-PMH down
  spends one full retry series before it gives up (`run_fetch` in
  `harvest.rs` ends the run on the first `Unreachable`, from `ListSets` or
  the first page). Without the stop, 7 missing days would mean 7 series
  before the judge. One series, from `Harvester::get` in `harvest.rs`
  (`max_retries` 5, `retry_base` 10 s, `DEFAULT_MAX_WAIT` 600 s, client
  timeout 300 s): at most 6 tries and 5 waits. The waits are 10, 20, 30,
  40 and 50 s, or `Retry-After` up to 600 s on 503 and 429 (a larger
  `Retry-After` ends the series at once). Worst case 6 x 300 s + 5 x 600 s
  = 4,800 s, 80 minutes; 503 answers without `Retry-After` give about
  150 s; `Retry-After: 600` on each gives about 50 minutes. Days fetched
  successfully before the failure add about 2.5 minutes each for `cs`.
  These bounds are computed from the code, not measured. They bound the
  failed request only: a request that succeeds on a later try returns
  `Ok`, and the fetch goes on to the next set, so a slow endpoint (for
  example 503 with `Retry-After: 600` and every sixth try answered) can
  make one day of `cs`, about 42 requests, take about 35 hours, and the
  unit's timeout ends the run before the judge. Other errors (a 4xx other
  than 401, 403, 404 and 429, an OAI error, a parse error) mark that
  category, and so the set's day, incomplete and the fetch goes on; the
  exception is such an error on `ListSets` with no stored answer, which
  ends the fetch (`harvest.rs`). A time limit checked before each day
  (`$SECONDS`) would bound the loop but not a fetch already running; it
  was not added. The days not tried are logged and left for the next run.
- Look back 7 days (`BACKFILL_DAYS`), through yesterday. Today is left out
  because the RSS fetch just covered it; if that fetch failed, today becomes
  yesterday for the next run. 7 days covers a host that was off over a long
  weekend. The worst case on a database with no harvest rows in the window
  is 5 weekdays and 2 weekend days of `cs`: about 5 x 41 + 2 x 1 requests
  plus one `ListSets`, about 13 minutes at the 3 s delay, before the judge
  runs. `WINDOW_DAYS` (60) would make that first run about 2.5 hours.
- Request cost. On a normal day: none to arXiv, and one local `missing`
  call. The daily timers run every day (`debian/researcher-daily.timer`,
  `OnCalendar=*-*-* 14:00:00 UTC`; `install-daily.sh` sets only hour and
  minute), and every RSS run writes a row for the day of the feed's
  `pubDate` (`rss_fetch.rs`, `run_rss_fetch`: `announce_day` is `pubDate`,
  else `lastBuildDate`, else the run's date). A feed with no items is
  recorded complete with 0 records; a mock with a Saturday `pubDate` gave a
  complete Saturday row. So when every run succeeds, every recent day has a
  row and `missing` lists nothing. The real weekend feed was not captured,
  so I do not know which `pubDate` arXiv sends on a Saturday. For a listed
  day: one `ListSets` request on almost every backfill, since the stored
  answer is used for 24 hours (`SET_LIST_MAX_AGE`) and RSS runs do not
  refresh it; then the whole set's first page (`run_fetch` probes it when no
  category of the day has records); then, if it has records, one request
  per category, 40 for `cs`. A weekday is about 42 requests. A weekend day
  or holiday is 2, plus up to 3 more (`CACHED_EMPTY_RETRIES`) if the empty
  answer is a cached one over 15 minutes old; the day is then complete and
  not listed again. A one-day fetch also re-requests any other `--set`
  whose row for that day is RSS-only (`Unrefreshed` needs harvest), so with
  several sets a listed day can cost more.
- `SETS` with the backfill on must be OAI-PMH set specs (`1723a029`). The
  RSS fetch takes either form: `rss_set_spec` in `rss_fetch.rs` passes a
  name without `:` through and translates `cs:cs:DC` to `cs.DC` and
  `physics:quant-ph` to `quant-ph`. The `harvests` rows are keyed by the
  `--set` string as given, for both sources. OAI-PMH has no set `cs.DC` or
  `quant-ph` (`tests/fixtures/oai/listsets_2026-12-12.txt` lists the eight
  top-level sets `cs econ eess math physics q-bio q-fin stat` and their
  `:` subsets). I do not know whether arXiv answers an unknown set with
  `badArgument` or `noRecordsMatch`; the latter would record the day
  complete with no records. Translating RSS names to OAI-PMH specs in the
  script would need the archive-to-group map (`quant-ph` is under
  `physics`), so the script refuses instead: it accepts an entry matching
  `^(cs|econ|eess|math|physics|q-bio|q-fin|stat)(:[A-Za-z-]+)*$` and exits 1
  on any other, before any command. `BACKFILL_DAYS=0` lifts the check.
  `physics` passes, though RSS reads it as the `physics.*` archive and
  OAI-PMH as the whole group; the backfill then stores more papers than RSS
  would, not fewer. `install-daily.sh` does not set `SETS`.
- A failed backfill does not fail the run. The judge and the digest run
  regardless of fetch results already; the backfill also leaves `status`
  alone, so a run whose RSS fetch worked exits 0.
- Each missing day is a separate `fetch --from D --until D`. One range from
  the oldest to the newest missing day would also refetch the non-final
  days between them.

## Ruled out

- `fetch --source auto` (OAI-PMH with the Atom fallback) for the backfill:
  fills a day with the papers submitted that day, not those announced, and
  records it complete. See Decisions. Reopen if Atom can select papers by
  announcement day.

- Refetching RSS-only days once they are old enough to become final, so the
  heatmaps stop showing `harvest pending` and the default `stats` range
  advances (the second effect named in AB-1241). Costs about 40 OAI-PMH
  requests every weekday for `cs`, against OAI-PMH, whose outages are why the
  RSS default exists. Out of scope by lead decision, 2026-12-17. Reopen if
  the heatmaps' `harvest pending` or the stalled default `stats` range
  becomes a problem in use; the change would be `missing` also listing
  `Unrefreshed` days at least `--refresh-days` old.
- Backfilling the whole `WINDOW_DAYS` (60). See the cost under Decisions.
  Reopen if gaps older than a week turn up in practice.

## Known gaps

- A weekday whose RSS feed has no items is recorded complete with 0 records
  (`run_rss_fetch`), so `missing` does not list it and the backfill does not
  fill it. This could happen if arXiv served an empty feed on an
  announcement day. Reopen if a weekday row with 0 records and no OAI-PMH
  harvest turns up; the change would be `missing` also listing RSS rows with
  0 records on weekdays, or `run_rss_fetch` not recording an empty feed.

## Verification

- Mutation checks of `daily.sh` at `1723a029`, each seen red and restored
  (case names from `crates/researcher/tests/scripts.sh`):
  1. `backfill=1` removed (no backfill step) -> "a past weekday missing from
     harvests is fetched after RSS", the failed-backfill cases and others.
  2. missing days listed but not fetched (`days=()`) -> "a past weekday
     missing ...", "each missing day is fetched with SETS ..." and the
     failed-backfill cases.
  3. a backfill fetch even with nothing missing (`days=($missing x)`) ->
     "defaults use RSS fetch ..." and every RSS-default case with exact
     calls.
  4. a failed backfill sets `status=1` -> "a failed backfill still judges
     and digests, logs the day, exits 0" and "a failed backfill stops the
     backfill, logs both days, exits 0".
  5. the `still missing` log line removed -> the same two cases.
  6. `--source auto` instead of `--source oai` -> "a past weekday missing
     ...", "each missing day ..." and the two failed-backfill cases.
  7. the `break` after a failed fetch removed -> "a failed backfill stops
     the backfill ...".
  8. the `backfill stopped; not tried` log line removed -> the same case.
  9. that line logged even when no day is left -> "a failed backfill still
     judges and digests ...".
  10. the `has no completed harvest; fetching it` log line removed -> "a
     missing day is logged before its fetch".
  11. the `SETS` check removed -> each "SETS=<RSS name> ... is rejected"
     case.
  12. the `SETS` check also with `BACKFILL_DAYS=0` -> "SETS takes an RSS
     name with BACKFILL_DAYS=0".
- Mutation checks of the Rust code:
  1. `plan.rs`: `unharvested` using `day_state(row, 3).needs_harvest()`
     (listing unrefreshed days too) ->
     `plan::tests::unharvested_lists_missing_and_incomplete_days_of_any_set`
     and `tests/missing.rs` fail. A first attempt at this mutation (adding
     `Unrefreshed` to the `matches!`) was vacuous, since `day_state(row, 0)`
     never returns `Unrefreshed`. (`f6ec08ea`.)
  2. `main.rs`: `missing`'s default `--until` today instead of yesterday ->
     `missing_defaults_until_to_yesterday` in `tests/missing.rs` fails.
- Gates: `cargo fmt --all -- --check`, `cargo clippy --locked --workspace
  --all-targets -- -D warnings`, `cargo test --locked -p researcher` and
  `bash crates/researcher/tests/scripts.sh`.
- No request was sent to arXiv; the script tests use a fake `researcher`.

## Left to do

- Capture arXiv's RSS feed on a Saturday or Sunday, to confirm which
  `pubDate` it carries and so which day the empty feed's row is written
  for (see Request cost under Decisions).
