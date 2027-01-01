---
status: shipped
opened: 2026-12-31
updated: 2026-12-31
task: AB-5854
branch: task/ab-5854
prs: []
---

# researcher: search and full text over the harvested corpus

Shipped in researcher 0.9.11 (schema 13): `GET /api/v1/papers/search`, an FTS5
search of titles and abstracts, and `GET /api/v1/papers/<id>/text`, which
returns a paper's extracted text and mirrors and extracts that one PDF the
first time it is asked for. Deploying it, and the first migration on the VM,
are the owner's. The index size on the VM's database was not measured; the
figures below are from a synthetic corpus.

## Goal

The owner asked on 2026-12-31 for the arXiv corpus to be something an agent
can consult while it works, not only a pipeline that judges, flags and then
reads. This is the researcher half; the autobahn MCP tools that proxy it
are a separate task that depends on this API.

## What shipped

- `papers_fts` (`crates/researcher/src/db.rs`, `PAPERS_FTS_SCHEMA`): an
  external-content FTS5 table over `papers(title, abstract)`, using the
  `porter unicode61 remove_diacritics 2` tokenizer, with insert, update and
  delete triggers on `papers`. The update trigger fires only when the title
  or abstract changes. Every migration path from 3 to 12 adds it and fills
  it with `'rebuild'`. The migration then runs
  `PRAGMA wal_checkpoint(TRUNCATE)` (`shrink_wal`).
- `crates/researcher/src/search.rs`: `fts_queries` sanitizes free text the
  way autobahn-server's `knowledge_fts_query` does
  (`crates/autobahn-server/src/service/docs.rs`): it splits on punctuation,
  drops contraction remainders and stopwords (the same list), deduplicates
  and quotes every term. It differs in four ways. It adds no prefix `*`.
  It caps a query at 32 terms rather than 64. It returns an AND form and an
  OR form, and `search` uses the OR form only when the AND form finds
  nothing. It does not drop the base of a negative contraction
  (`knowledge_words` drops those in `STOPWORD_NT_BASES`,
  `crates/autobahn-server/src/service/docs.rs`), so "don't" searches the
  term `don`. Hits are ranked by `bm25(papers_fts, 2.0, 1.0)`, and deleted
  papers are left out. A request can set `k`, `category` (case is ignored,
  and a cross-list category matches), `since` and `until`.
- `crates/researcher/src/fulltext.rs`: the text route. It reads
  `pdfs`/`texts` on the worker's read-only connection. When the paper has
  no text yet, it opens a read-write `Db`, uses the newest version in
  `gcs_objects` (listing the paper's prefix first if there is none), and
  downloads the PDF with `mirror::Bucket::download`. It then runs
  `extract::extract_one` and records the results with `mirror::record_pdf`
  and `extract::record_text`, which are factored out of `run_extract`. A
  `Mutex` allows one fetch at a time. A poisoned lock is still taken: it
  guards no data, and serve outlives a panic, so refusing it would answer
  `503 busy` to every later fetch until a restart (test
  `a_poisoned_fetch_lock_is_still_taken` in `fulltext.rs`).
- `serve --mirror <root>` (`RESEARCHER_MIRROR`), `--pdftotext` and
  `--text-max-size-mb` (default 50) in `crates/researcher/src/main.rs`.
  `researcher-serve.service` now reads `/etc/researcher/mirror.env` and may
  write under `-/srv/arxiv`. `/api/v1/health` lists two new capabilities,
  `paper_search` and `paper_text`.

## Measurements

These come from a synthetic corpus, not the VM's database. The script is not
in the tree: it generated 1,092,380 rows with 1.55 GB of title and abstract
text, using Zipf-distributed pseudo-words from a 200k vocabulary, and ran in
Python's sqlite3 3.46.1 on the build machine (x86, desktop class, local
disk). The same FTS5 definition and `'rebuild'` were used.

| What | Result |
| --- | --- |
| `'rebuild'` of the index | 550 s |
| Index size (file growth after a TRUNCATE checkpoint) | 777 MB, 50% of the text |
| WAL after the rebuild, before truncation | 781 MB |
| AND of two very common terms, bm25 order, LIMIT 20 | 5.5 s |
| One very common term | 3.4 s |
| OR of two very common terms | 3.0 s |
| One rare term | 0.06 s |

The VM's papers have about 1 GB of text (the task's figure; not measured
here). At the same ratio, the index would be about 0.5 to 0.8 GB, with as
much again in the WAL while the migration runs. That fits in the 5.9 GB free
on `/var/lib/researcher`, so the work did not stop on disk. The common-term
times are within the 9 s deadline for the search route, which it shares with
`/api/v1/papers`. The real vocabulary has stopwords, which `fts_queries`
drops, rather than synthetic top words, so these times are probably an
upper bound. That has not been measured.

## Decisions

- The index is external-content and keyed by `papers`' implicit rowid. A
  contentful table would store the abstracts a second time, about another
  1 GB. Implicit rowids are safe only while no write path replaces or
  deletes and re-inserts a paper, and nothing runs `VACUUM`. Today every
  write is `ON CONFLICT DO UPDATE` (`db.rs`, `stream.rs`), and no `VACUUM`
  appears under `crates/researcher/src`. The `PAPERS_FTS_SCHEMA` comment
  says to run `'rebuild'` if that changes. Reopen if a write path changes,
  or if `integrity-check` fails on the VM.
- The tokenizer stems words (`porter`), and queries use no prefix `*`.
  Stemming lets `caching` match `cache`. A prefix query fans out over a
  million abstracts and is slow. This is a deliberate difference from
  `knowledge_fts_query`. Reopen if query logs show misses that a prefix
  would have found.
- A query tries AND first, then falls back to OR. With OR alone, a two-word
  query returns every paper containing either word, which mostly means the
  common one. With AND alone, a long natural-language question finds
  nothing. The response field `matched` says which form ran.
- The migration builds the whole index in one transaction. Filling it in
  batches while the triggers are live risks an `'delete'` for a row the
  index does not yet hold, which corrupts an external-content index. The
  cost is the write lock for the length of the build (550 s
  synthetic). The README ("PDF mirror", next to the version 9 note) says to
  migrate with the timers stopped, the same procedure as the existing
  upgrade.
- The text route writes on its own read-write connection with a 10 s busy
  timeout, not through the write socket. Its writes are two rows, made
  inside `serve`, and `mirror fetch` and `mirror extract` already write
  `pdfs` and `texts` directly. With `--read-only` it serves only stored
  texts (`503 read_only`).
- The route takes no mirror lock. `mirror fetch` holds `<db>.mirror-lock`
  for hours, so taking it would refuse most demands. Files are written as
  `.part.<pid>` and renamed, and `record_pdf` and `record_text` are upserts,
  so a fetch that races `mirror fetch` on the same paper stores the same
  bytes twice.
- A recorded `failed` extraction is returned as `422 extraction_failed`
  with the stored stderr, and is not retried. `mirror extract` treats it
  the same way: it does not retry without `--retry`.
- Auth: `api.rs` has no token scheme. The task assumed one; the README says
  the API has no login and that access is limited to the hosts that can
  reach the listen address. These routes follow the same rule. Anyone who
  can reach the address can therefore make `serve` fetch PDFs. That is
  bounded to stored, non-deleted paper ids, one fetch at a time, and at most
  50 MB per PDF.

## Ruled out

- A hybrid stage (embeddings via the inference gateway, sqlite-vec). The
  owner recorded it as the follow-up, to build only if real query logs show
  FTS missing conceptual queries.
- Reusing `knowledge_fts_query` by depending on autobahn-server. That would
  pull the server and sqlx into the researcher binary. The function is short,
  and `search.rs` copies the stopword list and the rules.
- A contentful FTS table. It doubles the abstracts on a 20 GB volume (see
  Decisions). Reopen if the rowid assumption breaks and a rebuild is not
  acceptable.

## Left to do

- On the VM: back up, upgrade, and migrate with the timers stopped (the
  crate README, the version 13 note under "PDF mirror"). Record the real
  build time, the index size (`dbstat` or the file growth) and the WAL size,
  and check the result with
  `INSERT INTO papers_fts (papers_fts, rank) VALUES ('integrity-check', 1)`.
- Put `RESEARCHER_MIRROR` in `/etc/researcher/mirror.env`, if it is not
  there already, so that `serve` gets it.
- The autobahn MCP tools that proxy these routes (a separate task).

## Verification

- `cargo test --locked -p researcher`: all pass. The new tests are
  `tests/paper_search.rs` (6), `tests/paper_text.rs` (5),
  `db::tests::version_12_indexes_existing_papers`,
  `db::tests::harvests_keep_the_search_index_in_sync` (which uses FTS5
  `integrity-check`), `search::tests::*` (2, the first mirroring
  `knowledge_query_handles_fts5_syntax_and_punctuation`), and
  `fulltext::tests::pages_split_at_form_feeds`. Mirroring and extracting
  real text uses the installed pdftotext on
  `tests/fixtures/pdftotext/two-pages.pdf` and is skipped when pdftotext is
  absent. The failure paths use a stub pdftotext and always run.
- `cargo clippy --locked --workspace --all-targets -- -D warnings`: clean.
