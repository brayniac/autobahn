---
status: shipped
opened: 2026-12-17
updated: 2026-12-17
task: AB-1238
branch: task/ab-1238
prs: []
commits: [eadf938, e971acc, 862fa94, ae2cba0]
---

# researcher: RSS daily ingest (`rss.arxiv.org`) with Atom API `id_list` enrichment

## Goal

Move `researcher`'s daily announcement ingest off `oaipmh.arxiv.org/oai` (which
hung 60–180 s and returned HTTP 429/503 on 2026-12-17 while `rss.arxiv.org`
and `export.arxiv.org/api/query` served HTTP 200 in milliseconds) onto arXiv
RSS 2.0 (`https://rss.arxiv.org/rss/<set>`) enriched in batches through arXiv's
Atom 1.0 API (`https://export.arxiv.org/api/query?id_list=...`), while keeping
OAI-PMH date-range backfills intact (`fetch --from <date>` / `--source oai`),
degrading gracefully to RSS-only metadata when Atom is unreachable, and never
downgrading existing non-null OAI-PMH columns (`license`, `submitted`,
`comments`) in SQLite.

## Live capture findings (2026-12-17)

Before writing any parser code, live responses were captured and committed under
`crates/researcher/tests/fixtures/rss/` and `crates/researcher/tests/fixtures/atom/`
(`eadf938`):

- `https://rss.arxiv.org/rss/cs` returned 1,462 items (3.07 MB, Fastly
  `cache-control: max-age=84200`).
- **Four** `arxiv:announce_type` values appeared: `new` (870, all `v1`),
  `replace` (429, `v2`–`v5`), `cross` (106: 103 `v1`, 2 `v2`, 1 `v3`), and
  `replace-cross` (57, `v2`–`v5`).
- `<dc:rights>` carried the license URI on all 1,462/1,462 RSS items, while
  Atom entries carried no license element. Combining RSS + Atom populates every
  `papers` column (`submitted`, `latest_posted`, `latest_version`, `comments`,
  `license`, categories, UTF-8 authors).
- `<pubDate>` on RSS items is the announcement date at Eastern midnight
  (`Thu, 17 Dec 2026 00:00:00 -0500`), not v1 submission time; Atom `<published>`
  supplies the real v1 submission time.
- Atom `<id>` uses `http://arxiv.org/abs/...` even over HTTPS, returns entries
  in arbitrary order (not `id_list` order), accepts percent-encoded `%2C`/`%2F`
  in `id_list` (probed live with `2612.25151%2Ccs%2F0701001`, HTTP 200, 2
  entries), and emits an `<entry>` with `<id>https://arxiv.org/api/errors#...</id>`
  on malformed IDs (HTTP 400).
- Atom `<updated>` reflects the last version upload rather than a later
  cross-list announcement (`2010.06356v1` cross-listed on 2026-12-17 still had
  `<updated>2020-10-05T02:13:29Z</updated>`).
- Live RSS set-naming probe: `cs`, `stat`, `math`, `cs.DC`, `astro-ph`,
  `cs+stat`, and `physics` returned HTTP 200 (with `physics` covering only the
  `physics.*` archive, not `astro-ph`/`cond-mat`/`quant-ph`); OAI-PMH colon
  specs (`cs:cs:DC`, `physics:astro-ph`) returned HTTP 400 listing the valid
  archive names.

## What landed

- **Committed live fixtures** (`crates/researcher/tests/fixtures/{rss,atom}/`,
  `eadf938`, `e971acc`): trimmed 8-item `rss_cs_sample_2026-12-17.txt`,
  `rss_error_bad_archive_2026-12-17.txt`, full 10-entry
  `atom_id_list_2026-12-17.txt` (including old-style `cs/0701001v1` and
  `cs/0701004v4`), `atom_empty_2026-12-17.txt`,
  `atom_error_malformed_id_2026-12-17.txt`, and capture READMEs answering the
  capture checklist.
- **Pure XML parsers** (`crates/researcher/src/{rss,atom,lib}.rs`, `e971acc`,
  `ae2cba0`): `rss::parse_feed`, `rss::split_version`, and `atom::parse_feed`
  with zero I/O or clock dependencies, handling `new`/`replace`/`cross`/
  `replace-cross`, version suffixes, old-style slash IDs, XML entities,
  `primary_category` ordering, empty feeds, error feeds, and per-item/per-entry
  skipping of malformed records.
- **Non-destructive SQLite upsert** (`crates/researcher/src/db.rs`, `862fa94`):
  `PaperUpsert` and `Db::upsert_papers` preserving existing non-null `license`,
  `submitted`, `comments`, `latest_version`, `latest_posted`, and
  `primary_category` via `COALESCE`, using `COALESCE(papers.submitted,
  excluded.submitted)` when `submitted_is_fallback` is set so RSS-only fallback
  populates `submitted` for newly inserted `new`/`v1-cross` papers (keeping
  `match judge` working) without clobbering existing authoritative timestamps,
  while leaving `replace`/`replace-cross` without a fabricated `submitted`.
- **RSS fetcher + batched Atom enrichment** (`crates/researcher/src/rss_fetch.rs`,
  `crates/researcher/src/harvest.rs`, `862fa94`, `ae2cba0`): `RssFetcher`,
  `rss_set_spec` (passing native RSS specs and translating OAI-PMH colon specs),
  `run_rss_fetch` deduplicating across sets, batching Atom `id_list` queries
  (default 75, valid `1..=100`), pacing consecutive Atom batches by `delay`,
  flooring 429/503 retry waits at `delay` even on `Retry-After: 0`, short-circuiting
  remaining Atom batches on `Unreachable` to fall back to RSS metadata without
  stalling, taking `datestamp = atom.datestamp.max(announce_day)` so cross-list
  updates are not dropped by the staleness guard, and recording `harvests` rows
  honestly (`as_of = lastBuildDate` on clean runs, `NULL` + error on fallback/
  skips) without ever downgrading an existing `DayState::Final` row.
- **CLI, instance config, and `daily.sh`** (`crates/researcher/src/{instance,main}.rs`,
  `crates/researcher/scripts/daily.sh`, `862fa94`): `Source::Rss` (`source =
  "rss"` in `config.toml`), `fetch --source <rss|oai>` and `--atom-batch-size`
  (enforcing `--delay-secs >= 3` against live `export.arxiv.org`, rejecting
  date `--from`/`--until` on RSS with guidance to pass `--source oai`), and
  `daily.sh` defaulting non-stream runs to `fetch --source rss` (with
  `FETCH_SOURCE=oai` and optional `SETS` overrides; stream `from = "<URL>"`
  unchanged).
- **Tests and docs** (`crates/researcher/tests/{rss,instance}.rs`,
  `crates/researcher/tests/scripts.sh`, `crates/researcher/README.md`,
  `CHANGELOG.md`): unit, HTTP mock-server, CLI, and shell-script tests.

## Decisions (and why)

- **Honest `harvests.as_of` instead of fabricating `day + 3 days`:** `portal.rs`
  marks a submission day `Final` only when datestamp days `D+1..=D+4` have
  `as_of - day >= 3`. Fabricating a future `as_of` on RSS runs would misstate
  data provenance and block subsequent OAI-PMH backfills (which are still needed
  for `status="deleted"` tombstones). Instead, RSS records the true
  `lastBuildDate` (leaving RSS-only days `Unrefreshed` for OAI-PMH backfill and
  displaying `harvest pending` in portal tooltips while plotting all papers and
  flags), and never downgrades an already-`Final` row.
- **Keep `instance.rs` default `Source::Oai` while defaulting `daily.sh` to
  `FETCH_SOURCE=rss`:** Preserves backwards compatibility for direct
  `researcher fetch --from <date>` CLI usage and existing `tests/instance.rs`
  expectations, while switching deployed daily timers immediately to RSS without
  requiring manual edits to existing `config.toml` files.
- **Short-circuit Atom batches on `Unreachable` and exit 0 on graceful
  fallback:** Avoids stalling across ~20 Atom batches during an `export.arxiv.org`
  outage and lets `daily.sh` proceed cleanly to `match judge` and `match digest`
  instead of failing the daily run while still recording the fallback warning in
  stderr and `harvests.error`.

## Ruled out

- **Writing `day + 3 days` into `harvests.as_of` so RSS days read as `Final`:**
  Rejected because it fabricates a future timestamp, still leaves weekend days
  unlogged for `portal.rs`'s 4-day window, and would cause `fetch --source oai`
  backfills to skip days that lacked deleted-record tombstones. Reopen only if
  `portal.rs` gains a dedicated RSS-announcement finality model (e.g. skipping
  arXiv weekend skipDays and tracking source kind on `harvests`).
- **Using a single `+`-joined RSS request for all `--set` flags:** Rejected as
  the default because per-set requests preserve per-set counts and `harvests`
  rows (while explicit `--set cs+stat` still works if a caller wants it). Reopen
  if a deployment configures enough sets that per-set Fastly RSS fetches become
  a bottleneck.
- **Atom-based date-range backfill (`submittedDate` search_query fallback for
  OAI-PMH):** Explicitly deferred to a follow-up task per scope.

## Verification

- **Mutation checks (14/14 caught):** verified red then restored against:
  1. `rss.rs`: dropping `replace-cross` -> `captured_cs_sample_parses_all_announce_types_and_fields` failed.
  2. `rss.rs`: skipping abstract header stripping -> `captured_cs_sample_parses_all_announce_types_and_fields` failed.
  3. `rss.rs`: disabling `Feed error for query:` detection -> `captured_bad_archive_error_document_returns_feed_error` failed.
  4. `atom.rs`: dropping `http://arxiv.org/abs/` prefix -> `captured_id_list_parses_all_entries_including_old_style_ids` failed.
  5. `atom.rs`: disabling `api_error_entry` -> `captured_malformed_id_error_entry_returns_api_error` failed.
  6. `atom.rs`: omitting primary-category-first placement -> `primary_category_is_placed_first_even_when_listed_later` failed.
  7. `db.rs`: replacing `COALESCE(excluded.license, papers.license)` with `excluded.license` -> `upsert_papers_preserves_existing_non_null_license_submitted_and_comments` failed.
  8. `db.rs`: reversing fallback `COALESCE(papers.submitted, excluded.submitted)` -> `upsert_papers_fallback_submitted_populates_new_rows_without_clobbering_existing` failed.
  9. `rss_fetch.rs`: dropping `.max(self.delay)` retry wait floor -> `retry_waits_on_429_and_503_are_floored_at_delay_even_when_retry_after_is_zero` failed (`elapsed 4.75ms` vs `240ms`).
  10. `rss_fetch.rs`: dropping inter-batch `sleep(fetcher.delay())` -> `multi_set_rss_fetch_deduplicates_batches_atom_enrichment_with_pacing_and_stores_all_fields` failed.
  11. `rss_fetch.rs`: dropping the `DayState::Final` guard in `record_rss_harvest` -> `rss_fetch_never_downgrades_an_existing_final_oai_harvest_row` failed.
  12. `rss_fetch.rs`: removing the `Unreachable` break across Atom batches -> `atom_unreachable_falls_back_to_rss_metadata_and_stops_retrying_remaining_batches` failed.
  13. `main.rs`: removing the `>= 3 s` live Atom delay check -> `cli_fetch_source_rss_ingests_papers_and_validates_flags` failed.
  14. `scripts/daily.sh`: reverting default `FETCH_SOURCE` to `oai` -> `bash crates/researcher/tests/scripts.sh` failed.
- **Gates:** verified clean after all doc edits:
  - `cargo fmt --all -- --check`
  - `cargo clippy --locked --workspace --all-targets -- -D warnings`
  - `cargo test --locked -p researcher`
  - `bash crates/researcher/tests/scripts.sh`

## Left to do

- Follow-up task: Atom API fallback for OAI-PMH date-range backfills.
- Follow-up (optional): portal heatmap awareness of RSS-only instances so days
  ingested solely via RSS without OAI-PMH backfill do not remain marked
  `harvest pending`.
