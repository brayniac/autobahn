---
status: shipped
opened: 2026-12-17
updated: 2026-12-17
task: AB-1239
branch: task/ab-1239
prs: []
commits: [d021f1c, ab78d5d, 8b016e1, d301808]
---

# researcher: Atom API (`export.arxiv.org/api/query`) date-window fallback for OAI-PMH backfill and catch-up

Follow-up to [2026-12-17-researcher-rss-ingest.md](2026-12-17-researcher-rss-ingest.md) (AB-1238).

## Goal

Keep `researcher fetch --from <date>` backfills and multi-day catch-ups working
when `oaipmh.arxiv.org/oai` suffers an HTTP 429/503 outage (returning
`Unreachable`), by falling back automatically to paced date-window queries over
arXiv's Atom 1.0 API (`https://export.arxiv.org/api/query`) while keeping
OAI-PMH `arXivRaw` as the preferred path when healthy, preserving existing
`license`/`submitted`/`comments` columns via non-destructive upserts, and
fixing the `Retry-After: 0` immediate-retry bug observed on OAI-PMH HTTP 503
responses.

## Live capture findings (2026-12-17)

Before writing harvester code, live date-window queries against
`https://export.arxiv.org/api/query` were probed (paced >= 4 s apart) and five
raw timestamped fixtures were committed under
`crates/researcher/tests/fixtures/atom/` (`d021f1c`):

- **`lastUpdatedDate:[...]` is rewritten server-side to `submittedDate`:**
  Querying `cat:cs.DS AND lastUpdatedDate:[202612160000 TO 202612162359]` at
  `2026-12-17T16:56:14Z` echoed
  `search_query=cat:cs.DS AND submittedDate:"202612160000 TO 202612162359"` in
  `<title>` and returned the exact same 33 v1 entries as `submittedDate`,
  omitting `1407.0950v5` (a `cs.DS` paper revised on `2026-12-16T09:52:50Z`).
  Atom date-window backfill therefore queries `submittedDate` explicitly and
  documents that it covers v1 submissions (including cross-lists into the
  queried category) rather than revisions of older papers or `status="deleted"`
  tombstones.
- **12-digit UTC minute precision:** Sending 14-digit
  `[20261215000000 TO 20261215235959]` echoed `202612150000 TO 202612152359`
  with the same 885 results as 12-digit `YYYYMMDDHHMM`.
- **Category wildcard vs exact archive matching differs:**
  - `cat:cs` returned `totalResults = 0`, whereas `cat:cs.*` and
    `(cat:cs OR cat:cs.*)` both returned `totalResults = 885`.
  - `cat:quant-ph.*` returned `totalResults = 0`, whereas `cat:quant-ph` and
    `(cat:quant-ph OR cat:quant-ph.*)` both returned `totalResults = 131`.
  - Full OAI `physics` 13-archive OR-query returned HTTP 200 with
    `totalResults = 611` on `2026-12-15`.
- **Pagination, empty, and past-end responses:** `start=0&max_results=5` and
  `start=5&max_results=5` with `sortBy=submittedDate&sortOrder=ascending`
  returned 5 non-overlapping entries each (`totalResults = 885`); an empty
  window (`cs.GL` on `2026-12-13`) returned HTTP 200 with `totalResults = 0`
  and 0 entries; `start=50` when `totalResults = 26` returned HTTP 200 with 0
  entries. Feed `<updated>` matched the request UTC time (`age: 0`,
  `x-cache: MISS`).
- **URL encoding:** `reqwest::Url::parse_with_params` encoding (`%3A`, `%5B`,
  `%5D`, `%28`, `%29`, `+`, unencoded `*`) was accepted directly (HTTP 200).

## What landed

- **Live date-window fixtures and pure query builders**
  (`crates/researcher/tests/fixtures/atom/`, `crates/researcher/src/atom.rs`,
  `d021f1c`): five committed raw fixtures (`page1`, `page2`, `empty`,
  `past_end`, `quant_ph`), updated capture README, and pure
  `atom::category_query` / `atom::date_window_query` handling top-level sets,
  single-category archives, OAI colon specs, the `physics` group, `+`-joined
  specs, and minute-level UTC bounds with strict character validation.
- **Retry-After floor fix and completed-day tracking**
  (`crates/researcher/src/harvest.rs`, `ab78d5d`): `Harvester::get` floors
  retry waits at `self.delay` (`wait.max(self.delay).min(self.max_wait)`),
  eliminating `wait_secs=0` immediate retries on `Retry-After: 0` or past
  HTTP-dates; `FetchReport::completed` records every `(set, day)` completed by
  OAI-PMH in the run so Atom fallback skips them.
- **Atom date-window harvester and OAI->Atom fallback orchestration**
  (`crates/researcher/src/atom_fetch.rs`, `crates/researcher/src/lib.rs`,
  `ab78d5d`): `AtomHarvester` (default `page_size = 500`, `max_window_results =
  10_000` with recursive minute-window splitting, shared pacing across pages,
  splits, and days, retry waits floored at `self.delay`, truncation guard on 0
  entries before `totalResults`, non-destructive `Db::upsert_papers` preserving
  existing `license`/`submitted`/`comments`), `run_atom_fetch`, and
  `run_fetch_with_atom_fallback`.
- **CLI, instance config, and `daily.sh` wiring**
  (`crates/researcher/src/{instance,main}.rs`,
  `crates/researcher/scripts/daily.sh`, `crates/researcher/tests/scripts.sh`,
  `8b016e1`): `Source::Atom` (`source = "atom"`), `fetch --source
  <auto|oai|atom|rss>` and `--no-fallback` (default date-range `fetch` and
  `--source auto` fall back to Atom on OAI-PMH `Unreachable`; `--source oai`
  and `--no-fallback` keep OAI-PMH strict; `--source atom` queries Atom
  directly and enforces `--delay-secs >= 3` against live `export.arxiv.org`;
  fallback against live `export.arxiv.org` clamps Atom pacing to `>= 3 s`),
  and `FETCH_SOURCE=auto|atom` in `daily.sh`.
- **Tests and docs** (`crates/researcher/tests/{atom_fetch,instance}.rs`,
  `d301808`, `crates/researcher/README.md`, `CHANGELOG.md`).

## Decisions (and why)

- **Skip `oai_report.completed` during Atom fallback:** When OAI-PMH succeeds
  on recent days (e.g. yesterday, which is `DayState::Unrefreshed` because it
  is `< refresh_days` old) before hitting `Unreachable` on an older day,
  re-harvesting those days via Atom would waste requests and overwrite OAI-PMH
  record counts. Passing `oai_report.completed` via `AtomFetchPlan::skip_days`
  limits Atom fallback strictly to the remaining unharvested set-days.
- **Use `feed.updated` (UTC request time) for `harvests.as_of`:** Unlike
  OAI-PMH's CDN, Atom responses are uncached (`age: 0`) and stamp `<updated>`
  with the current UTC time. Recording `as_of = feed.updated` lets past days
  `>= refresh_days` old become `DayState::Final` (so portal heatmaps and
  incremental runs skip them cleanly) while keeping recent days
  `< refresh_days` old `DayState::Unrefreshed` so OAI-PMH refreshes them once
  healthy.
- **Keep `--source oai` strict while defaulting omitted `--source` and
  `--source auto` to OAI-PMH with Atom fallback:** Matches the expectation that
  `researcher fetch --from <date>` survives an OAI-PMH outage automatically
  while giving operators an explicit `--source oai` (or `--no-fallback`) escape
  hatch when they want strict `arXivRaw`-only harvesting.

## Ruled out

- **Querying `lastUpdatedDate:[...]` for Atom date-window backfills:** Ruled
  out by live capture (`2026-12-17T16:56:14Z`), which showed `export.arxiv.org`
  rewrites `lastUpdatedDate:[...]` to `submittedDate` server-side and returns
  zero revisions of older papers. Reopen only if arXiv changes its Atom search
  index to support genuine `lastUpdatedDate` range filters.
- **Blindly mapping every top-level set to `cat:<set>.*`:** Ruled out by live
  capture (`cat:quant-ph.*` returned `totalResults = 0` vs `131` for
  `cat:quant-ph`). Reopen only if arXiv stops serving bare single-category
  archive terms.

## Verification

- **Mutation checks (11/11 caught):** verified red (with out-of-tree backups
  and clean restore) against:
  1. `harvest.rs`: dropping `.max(self.delay)` retry floor -> `oai_retry_after_zero_and_past_http_date_are_floored_at_delay` failed.
  2. `atom_fetch.rs`: dropping `.max(self.delay)` retry floor -> `atom_retry_after_zero_and_past_http_date_are_floored_at_delay` failed.
  3. `atom_fetch.rs`: dropping inter-page `sleep(self.delay)` -> `atom_pagination_walks_captured_pages_with_pacing` failed.
  4. `atom_fetch.rs`: disabling day-window splitting -> `atom_splits_day_into_subwindows_when_total_results_exceeds_limit` failed.
  5. `atom_fetch.rs`: disabling zero-entry truncation guard -> `atom_zero_entries_before_total_results_marks_day_incomplete` failed.
  6. `atom_fetch.rs`: dropping `skip_days` check -> `oai_mid_run_429_outage_skips_completed_oai_days_and_falls_back_for_remaining_only` failed.
  7. `atom_fetch.rs`: disabling OAI->Atom fallback -> `oai_list_sets_503_outage_falls_back_to_atom_and_marks_final_vs_unrefreshed` failed.
  8. `atom.rs`: dropping `SINGLE_CATEGORY_ARCHIVES` handling -> `category_query_maps_top_level_colon_single_archive_physics_and_compound_sets` failed.
  9. `db.rs`: clobbering existing `license` in authoritative `upsert_papers` -> `atom_backfill_preserves_existing_oai_license_submitted_and_comments` failed.
  10. `main.rs`: ignoring `--no-fallback` on default OAI source -> `cli_fetch_auto_fallback_no_fallback_and_source_atom_work_end_to_end` failed.
  11. `main.rs`: dropping live `>= 3 s` delay guard for `--source atom` -> `cli_fetch_auto_fallback_no_fallback_and_source_atom_work_end_to_end` failed.
- **Gates:**
  - `cargo fmt --all -- --check`
  - `cargo clippy --locked --workspace --all-targets -- -D warnings`
  - `cargo test --locked -p researcher` (note: raised `ulimit -n 4096` locally on macOS where default `256` exhausts FDs across parallel `tests/portal.rs`)
  - `bash crates/researcher/tests/scripts.sh`

## Left to do

- Optional follow-up: record harvest provenance (`oai` vs `atom` vs `rss`) on
  `harvests` if operators later want an automatic OAI-PMH pass to revisit
  historical Atom-finalized days to capture `license` and `status="deleted"`
  tombstones.
