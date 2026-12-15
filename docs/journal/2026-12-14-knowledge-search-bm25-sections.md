---
status: shipped
opened: 2026-12-14
updated: 2026-12-14
task: AB-582
branch: task/ab-582
prs: []
commits: [d5e4549]
---

# Knowledge search: OR matching, BM25 ranking and section indexing

## Goal

`search_knowledge` used `fts_query` (`crates/autobahn-server/src/service/mod.rs`),
which turns every word into a quoted prefix term joined by spaces (FTS5 AND).
Natural-language questions returned nothing unless one doc contained every word,
while long docs (such as lead handoffs) matched on common function words and
returned only a 16-token snippet with no indication of which section matched.

Make `search_knowledge` match any significant query word, rank results by
weighted FTS5 BM25 over markdown sections, return the best-matching section per
doc with its heading and capped text, backfill existing docs automatically on
upgrade, and keep `search_tasks` AND behaviour and visibility rules unchanged.

## What shipped

Landed in `d5e4549`:

- Migration `0020_doc_sections_fts.sql`
  (`crates/autobahn-server/migrations/0020_doc_sections_fts.sql`): drops
  `docs_fts` (nothing else reads it) and creates `doc_sections_fts` with columns
  `(doc_id UNINDEXED, position UNINDEXED, title, heading, body)`.
- Markdown section splitter (`split_sections` in
  `crates/autobahn-server/src/service/docs.rs`, reusing `atx_heading` and the
  now-public `fence_marker` in `crates/autobahn-types/src/markdown.rs`): splits
  on CommonMark ATX headings (`#`..=`######`) outside fenced code blocks, keeps
  text before the first heading as its own section, splits sections longer than
  4,000 characters (`MAX_SECTION_CHARS`) at paragraph boundaries (falling back
  to lines and characters for a single oversized block), and emits one empty
  section for an empty body so the doc stays searchable by title.
- Startup backfill (`Service::ensure_doc_sections_indexed`, called from
  `Service::open_with` in `crates/autobahn-server/src/service/mod.rs`): indexes
  every existing doc's current version in one `BEGIN IMMEDIATE` transaction when
  `doc_sections_fts` is empty and `docs` is non-empty, with a read-only fast
  path so subsequent starts take no write lock and do nothing.
- `write_doc` (`service/docs.rs`) replaces the doc's rows in `doc_sections_fts`
  in the same transaction as the write.
- Knowledge query builder (`knowledge_fts_query` in `service/docs.rs`): drops an
  86-word sorted list of common English stopwords (falling back to the original
  words when every word is a stopword), deduplicates case-insensitively, quotes
  every term, appends `*` only for terms of 3+ characters, and joins with `OR`.
  `fts_query` in `service/mod.rs` and `search_tasks` are unchanged.
- `search_knowledge` (`service/docs.rs`): queries `doc_sections_fts` inside a
  CTE with `bm25(doc_sections_fts, 0.0, 0.0, 5.0, 2.0, 1.0)`, applies
  `push_visible` and project/customer scope inside the CTE before deduplication,
  deduplicates with `ROW_NUMBER() OVER (PARTITION BY doc_id ORDER BY score ASC,
  position ASC)` so at most one hit per doc is returned, and applies `LIMIT`
  over docs. `snippet()` prefers column 4 (`body`) and falls back to `-1` when
  the section body is empty.
- `DocHit` (`crates/autobahn-server/src/model.rs`) keeps `customer`, `project`,
  `path`, `title` and `snippet`, and adds `section_heading: Option<String>`,
  `section_text: String` (capped at 1,500 characters, `MAX_SECTION_TEXT_CHARS`)
  and `section_truncated: bool`.
- `search_knowledge` tool description updated in
  `crates/autobahn-server/src/mcp.rs`.
- 10 unit tests in `service/docs.rs`, 9 integration tests in
  `crates/autobahn-server/tests/service.rs`, and structured response assertions
  in `crates/autobahn-server/tests/mcp.rs`.

Verified on 2026-12-14:

- `cargo fmt --all -- --check`: passed.
- `cargo clippy --locked --workspace --all-targets -- -D warnings`: passed (0
  warnings).
- `cargo test --locked -p autobahn-server`: all test suites passed (including
  51 lib unit tests, 50 `tests/service.rs` tests, 6 `tests/mcp.rs` tests, and
  all remaining integration suites).

## Decisions

- **BM25 weights `(0.0, 0.0, 5.0, 2.0, 1.0)` for `(doc_id, position, title,
  heading, body)`**: `doc_id` and `position` are `UNINDEXED` (`0.0`). Weighting
  `title` at `5.0` and `heading` at `2.0` above `body` (`1.0`) puts docs whose
  title or section heading names the topic above incidental mentions in body
  text and selects the dedicated section within a long doc. Because SQLite FTS5
  applies BM25 term-frequency saturation (`k1 = 1.2`) after multiplying column
  counts by column weights, a single match in a title saturates below `2.2 *
  idf` and does not overwhelm a concise section matching multiple rarer query
  terms in its body.
- **Exact match for 1-2 character terms under OR; prefix `*` for 3+ characters
  (`MIN_PREFIX_CHARS = 3`)**: under AND, a short prefix narrowed results; under
  OR, `"c"*` or `"pr"*` matches nearly every doc in the corpus, flooding
  results with noise and scanning huge posting lists. Exact quoting keeps short
  technical tokens (`io`, `db`, `c`, `go`, `pr`, `ci`, `fd`, `s3`) searchable
  without fan-out while 3+ character terms keep prefix matching for stems and
  abbreviations (`lat` -> `latency`).
- **Punctuation-only queries return an empty list**: after validating any
  explicit customer or project scope, a query with no alphanumeric/`_` tokens
  (such as a lone `-` or `*`) returns `Ok(vec![])` rather than an error, so
  arbitrary FTS5 punctuation never fails the call.
- **Synchronous startup backfill in `Service::open_with`**: checking
  `NOT EXISTS (SELECT 1 FROM doc_sections_fts) AND EXISTS (SELECT 1 FROM docs)`
  is O(1) and read-only on subsequent starts. When backfill is needed, it
  re-checks inside a single `BEGIN IMMEDIATE` transaction so concurrent openers
  cannot duplicate rows and a crash rolls back cleanly. Running it inside
  `Service::open_with` guarantees both `serve` and CLI subcommands (such as
  `search-eval`) see an indexed table immediately after upgrade.
- **Snippet column preference**: `snippet(doc_sections_fts, -1, ...)` chose the
  earliest column on a tie (`title`), repeating the doc title instead of showing
  a body excerpt (caught by `former_keys_resolve_over_mcp_and_the_api` in
  `tests/mcp.rs`). Using `COALESCE(NULLIF(snippet(..., 4, ...), ''),
  snippet(..., -1, ...))` keeps body excerpts when the section has body text and
  falls back to heading/title when the body is empty.

## Ruled out

- **Prefix matching on 1-2 character terms under OR**: matches too many
  unrelated docs and weakens ranking precision. Reopen if short-prefix search is
  ever needed and paired with a length penalty or minimum match threshold.
- **Keeping `docs_fts` alongside `doc_sections_fts`**: nothing reads `docs_fts`
  after moving `search_knowledge`, so keeping it doubles write work and storage.
  Reopen if a whole-doc query needs cross-section proximity (`NEAR`).
- **Background async backfill at server start**: docs are small relative to
  attempt trajectories, and synchronous backfill in `Service::open_with` avoids
  a window where early searches return incomplete results or CLI commands skip
  backfill. Reopen if a database grows so large that startup backfill takes
  noticeably long.
- **Embeddings or an external search engine**: out of scope for the single-file
  SQLite deployment. Reopen if `search-eval` shows lexical BM25 misses too many
  conceptual or synonym queries.

## Left to do

Nothing for AB-582. Evaluate ranking quality and tune weights or stopwords once
Knowledge 1's `search-eval` harness is available.
