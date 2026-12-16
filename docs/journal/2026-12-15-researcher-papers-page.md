---
status: shipped
opened: 2026-12-15
updated: 2026-12-15
task: AB-575
branch: task/ab-575
prs: []
---

# Papers list and search page in `researcher serve`

Related: `crates/researcher/docs/design-feedback.md` ("Later pages", step 4 of
its build order).

## Goal

A page in `researcher serve` that lists paper metadata newest first, searches
it by title, author, category and date, and shows each paper's verdicts with a
link to arXiv.

## What shipped

`GET /papers` (`crates/researcher/src/papers.rs`), routed from
`portal::route`. The earlier pages (`/`, `/day/<date>`) list flagged pairs
only, and the title filter on `/` searches flags; neither could list or find a
paper the judge had not flagged.

## Decisions

- `LIKE`, with no FTS5 table and no schema change. On a copy of a database of
  1,077,025 papers, over HTTP from a release build with a warm page cache on an
  Apple M4 Max, the median of 10 requests was 0.70 s for a title word that
  matches nothing and 0.002 s for a common one (more in the crate's README,
  "Papers page"). Reopen if a search on the deployed host takes over about 2 s;
  a cold page cache and the deployed host were not measured.
- No count of matches. Counting reads every matching row even when the first
  page is found at once. The page reads one row past the 50 it shows to decide
  whether to link to a next page.
- Verdicts are those of the instance's model under the current prompts, the
  rule of the other pages, so `/papers` also answers 503 without a model.

## Ruled out

- `EXISTS` on `paper_categories` for the category filter. In sqlite3, for a
  category with few papers (`cs.GL`), it took 0.97 s against 0.02 s for
  `id IN (SELECT ...)`. The cost is that a large category (`cs.LG`) takes
  0.87 s over HTTP, because every paper in it is read and sorted. Reopen if
  browsing large categories is too slow: walking `papers_submitted` would suit
  those.

## Verification

- `cargo fmt --all -- --check`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test -p researcher`
- `bash crates/researcher/tests/scripts.sh`

All pass. `tests/papers.rs` runs `serve` on a temporary database; 15 mutations
of `papers.rs` (among them dropping the title filter, the author filter and the
wildcard escaping) each failed at least one of its tests.
