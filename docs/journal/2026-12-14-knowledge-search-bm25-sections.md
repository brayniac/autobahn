---
status: shipped
opened: 2026-12-14
updated: 2026-12-15
task: AB-582
branch: task/ab-582
prs: []
commits: [d5e4549, 90343f6, 080a58a]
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

Landed in `d5e4549`, `90343f6` and `080a58a`:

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
- Knowledge query builder (`knowledge_fts_query` in `service/docs.rs`): drops
  English contraction remainders (`'s`, `'t`, `'d`, `'m`, `'ll`, `'re`, `'ve`),
  drops a sorted list of common English stopwords and negative `'t`
  contractions (falling back to the extracted words when every word is a
  stopword), deduplicates case-insensitively, caps at 64 distinct terms
  (`MAX_QUERY_TERMS`), quotes every term, appends `*` only for terms of 3+
  characters, and joins with `OR`. `fts_query` in `service/mod.rs` and
  `search_tasks` are unchanged.
- `search_knowledge` (`service/docs.rs`): queries `doc_sections_fts` inside a
  CTE selecting only `rowid`, `doc_id`, `bm25(doc_sections_fts, 0.0, 0.0, 5.0,
  2.0, 1.0)` and `position`, with `push_visible` and project/customer scope
  inside the CTE before deduplication. Deduplicates with `ROW_NUMBER() OVER
  (PARTITION BY doc_id ORDER BY score ASC, position ASC)` so at most one hit
  per doc is returned and applies `LIMIT` over docs. After dedup and `LIMIT`,
  the outer query joins `doc_sections_fts` by `rowid` with a second `MATCH` on
  the same query in the same statement to fetch `heading`, `body` and
  `snippet()` only for the chosen rows. `CROSS JOIN` and a unary `+` on
  `rowid` make SQLite scan the matches once. `snippet()` prefers column 4 (`body`) and falls back to `-1` when the
  section body is empty.
- `DocHit` (`crates/autobahn-server/src/model.rs`) keeps `customer`, `project`,
  `path`, `title` and `snippet`, and adds `section_heading: Option<String>`
  (capped at 200 characters, `MAX_SECTION_HEADING_CHARS`),
  `section_text: String` (capped at 1,500 characters, `MAX_SECTION_TEXT_CHARS`)
  and `section_truncated: bool`. Comments and the `search_knowledge` tool
  description (`crates/autobahn-server/src/mcp.rs`) note the 64-term cap, the
  heading cap, that a match can lie past the `section_text` cut (shown only in
  `snippet`), and that a piece of a split section is not marked as cut unless
  that piece itself exceeds 1,500 characters.
- 16 unit tests in `service/docs.rs`, 14 integration tests and 1 ignored
  benchmark in `crates/autobahn-server/tests/service.rs`, and structured
  response assertions in `crates/autobahn-server/tests/mcp.rs`.

Verified on 2026-12-15:

- `cargo fmt --all -- --check`: passed.
- `cargo clippy --locked --workspace --all-targets -- -D warnings`: passed (0
  warnings).
- `cargo test --locked -p autobahn-types`: passed (24 lib unit tests, 4
  `tests/turns.rs`).
- `cargo test --locked -p autobahn-server`: all test suites passed (including
  56 lib unit tests, 54 `tests/service.rs` tests with 1 ignored benchmark, 6
  `tests/mcp.rs` tests, and all remaining integration suites).
- Mutation checks verified red: removing the project filter or customer filter
  fails `search_knowledge_respects_project_customer_and_unscoped_filters`;
  lowering heading BM25 weight from `2.0` to `1.0` fails
  `search_knowledge_weights_section_heading_above_body`; removing the
  `still_empty` re-check inside `write_tx()` fails
  `two_processes_opening_unfilled_db_backfill_once` (1,200 rows instead of
  600); truncating the loop in `split_oversized_line` fails
  `split_sections_splits_oversized_paragraph_without_losing_text`; removing
  `level <= 6` in `split_sections` fails
  `split_sections_does_not_treat_seven_hashes_as_heading`.

### Benchmark (two-phase query)

Synthetic corpus in `search_knowledge_bench_common_words`
(`crates/autobahn-server/tests/service.rs`): 400 docs, 15 sections per doc
(6,000 sections total, 2,400 characters per section), with both query words
(`"throughput latency"`) present in every section, `limit = 10`, 5 timed runs
after 1 warmup.

Command:

```sh
cargo test --release --locked -p autobahn-server --test service search_knowledge_bench_common_words -- --ignored --nocapture
```

- Before `90343f6` (`heading`, `body` and `snippet()` evaluated in the CTE for
  all 6,000 matching sections): median `0.6696 s` (min `0.3553 s`, max
  `0.8222 s`; runs `0.8222 s`, `0.6696 s`, `0.3553 s`, `0.7639 s`, `0.6592 s`).
- After `90343f6` (CTE selects `rowid`, `doc_id`, `score`, `position`; outer
  `CROSS JOIN doc_sections_fts` fetches `heading`, `body` and `snippet()` for
  only the 10 chosen rowids): median `0.0681 s` (min `0.0270 s`, max
  `0.0856 s`; runs `0.0681 s`, `0.0826 s`, `0.0270 s`, `0.0856 s`, `0.0641 s`).

The second review found that the outer query as written in `90343f6` ran the
`MATCH` once per chosen row, which repeats the prefix expansion. On a synthetic
vocabulary of 30,000 words sharing eight 3-letter prefixes, a query of two such
prefixes with `limit = 100` took 2.33 CPU s, against 0.25 s before `90343f6` and
0.10 s with one scan (Python's SQLite, one corpus). The outer query now scans
the matches once. On the benchmark above, four alternating pairs of release runs
gave medians of 0.056, 0.208, 0.100 and 0.092 s with one `MATCH` per row and
0.061, 0.033, 0.053 and 0.020 s with one scan, on a heavily loaded machine.

## Decisions

- **BM25 weights `(0.0, 0.0, 5.0, 2.0, 1.0)` for `(doc_id, position, title,
  heading, body)`**: `doc_id` and `position` are `UNINDEXED` (`0.0`). Weighting
  `title` at `5.0` and `heading` at `2.0` above `body` (`1.0`) puts docs whose
  title or section heading names the topic above incidental mentions in body
  text and selects the dedicated section within a long doc. A one-word title
  match scores up to about `2 * idf` and can outrank two rarer words in the
  body of a section longer than average; this is accepted until ranking is
  measured on real questions with AB-581's tool.
- **Defer `heading`, `body` and `snippet()` until after dedup and `LIMIT`**:
  under OR, common query words match a large fraction of the table; computing
  `snippet()` and reading `body` inside the CTE before deduplicating and
  limiting scaled with total matching sections instead of `limit`. A single
  statement with a second `MATCH` joined on `rowid` keeps both reads on the
  same SQLite snapshot and cuts median query time on the 6,000-section common-word
  corpus from `0.6696 s` to `0.0681 s`.
- **Exact match for 1-2 character terms under OR; prefix `*` for 3+ characters
  (`MIN_PREFIX_CHARS = 3`)**: under AND, a short prefix narrowed results; under
  OR, a 1- or 2-character prefix such as `"c"*` or `"pr"*` expands to every
  word starting with those letters, widening the match set and scanning large
  posting lists. Exact quoting keeps short technical tokens (`io`, `db`, `c`,
  `go`, `pr`, `ci`, `fd`, `s3`) searchable without prefix expansion while 3+
  character terms keep prefix matching for stems and abbreviations (`lat` ->
  `latency`).
- **Drop English contraction remainders (`'s`, `'t`, `'d`, `'m`, `'ll`, `'re`,
  `'ve`)**: splitting strictly on non-alphanumerics turned `"doesn't"` into
  `doesn` + `t` and `"it's"` into `it` + `s`, leaving bare `"t"` and `"s"`
  terms that matched every contraction or possessive in the index. Stripping
  the suffix on apostrophe-bearing tokens removes those leftover terms while
  keeping standalone `"t"`/`"s"` searchable, and checking negative `'t`
  contraction stems (`doesn't`, `don't`, `won't`, etc.) only when written with
  `'t` drops them as stopwords without dropping standalone words like `"won"`.
- **Cap distinct query terms at 64 (`MAX_QUERY_TERMS`) and `section_heading` at
  200 characters (`MAX_SECTION_HEADING_CHARS`)**: bounding distinct terms after
  stopword removal prevents a long query from building an OR expression
  with thousands of terms, and capping `section_heading` prevents an oversized ATX heading line
  from making a response arbitrarily large.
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
  `export`) see an indexed table immediately after upgrade.
- **Snippet column preference**: `snippet(doc_sections_fts, -1, ...)` chose the
  earliest column on a tie (`title`), repeating the doc title instead of showing
  a body excerpt (caught by `former_keys_resolve_over_mcp_and_the_api` in
  `tests/mcp.rs`). Using `COALESCE(NULLIF(snippet(..., 4, ...), ''),
  snippet(..., -1, ...))` keeps body excerpts when the section has body text and
  falls back to heading/title when the body is empty.

## Ruled out

- **Prefix matching on 1-2 character terms under OR**: expands to too many
  unrelated words and widens posting-list scans. Reopen if short-prefix search
  is ever needed and paired with a length penalty or minimum match threshold.
- **Keeping `docs_fts` alongside `doc_sections_fts`**: nothing reads `docs_fts`
  after moving `search_knowledge`, so keeping it doubles write work and storage.
  Reopen if a whole-doc query needs cross-section proximity (`NEAR`).
- **Background async backfill at server start**: docs are small relative to
  attempt trajectories, and synchronous backfill in `Service::open_with` avoids
  a window where early searches return incomplete results or CLI commands skip
  backfill. Reopen if a database grows so large that startup backfill takes
  noticeably long.
- **Embeddings or an external search engine**: out of scope for the single-file
  SQLite deployment. Reopen if evaluation with AB-581's tool shows lexical BM25
  misses too many conceptual or synonym queries.

## Left to do

Nothing for AB-582. On the synthetic `search-eval` fixture at `k = 5` (19 scored
questions), recall@1 is 0.789, recall@5 is 0.895 and MRR@5 is 0.833, against
0.316 for all three with the previous search; both control questions return
hits. Run `search-eval` on real questions before changing weights or stopwords.
