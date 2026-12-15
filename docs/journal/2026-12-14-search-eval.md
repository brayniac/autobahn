---
status: shipped
opened: 2026-12-14
updated: 2026-12-14
task: AB-581
branch: task/ab-581
prs: []
commits: [0b28cfd]
---

# Retrieval evaluation for `search_knowledge` (`search-eval`)

## Goal

`Service::search_knowledge` (`crates/autobahn-server/src/service/docs.rs`) is
about to change (OR matching, section-level indexing, more sources, and possibly
embeddings later). Before changing search, add a measurement tool and synthetic
fixture so every retrieval change can be evaluated against recall@1, recall@k,
MRR@k, zero-hit rate, and control queries without touching `search_knowledge` or
`fts_query`.

## What shipped

- `crates/autobahn-server/src/search_eval.rs`: TOML question file parser and
  validator (`parse_questions`, `load_questions`, `validate_questions`), pure
  scoring library (`first_expected_rank`, `score`, `DocKey`, `ScoreInput`,
  `EvalReport`, `Totals`), service runner (`evaluate`) and text formatter
  (`format_text`).
- `Service::human_actor` in `crates/autobahn-server/src/service/auth.rs`:
  read-only lookup of a user's human actor by handle so `search-eval` never
  writes `tokens.last_used_at`.
- `autobahn-server search-eval` subcommand in
  `crates/autobahn-server/src/main.rs` taking `--questions <FILE>`,
  `--user <HANDLE>`, `--k <N>` (default 5, 1..=100) and `--json`.
- Synthetic fixture under `crates/autobahn-server/tests/`: 12 invented docs
  across one customer (`northstar`) and two projects (`CORE`, `BILL`) in
  `crates/autobahn-server/tests/search_eval.rs`, and 15 questions (6 keyword
  queries, 7 natural-language questions with stopwords including two
  `"why did ... drop"` queries, and 2 controls) in
  `crates/autobahn-server/tests/fixtures/search_eval/questions.toml`.
- Documentation in `docs/design.md` ("Retrieval evaluation (`search-eval`)") and
  `CHANGELOG.md` under Unreleased.

Verified on 2026-12-14 with `cargo fmt --all -- --check`,
`cargo clippy --locked --workspace --all-targets -- -D warnings`, and
`cargo test --locked -p autobahn-server`; all passed.

## Baseline

Measured on the 12-doc / 15-question synthetic fixture against the unchanged
AND-based `fts_query` (`crates/autobahn-server/src/service/mod.rs`) with:

```sh
cargo test --locked -p autobahn-server --test search_eval fixture_baseline_eval -- --nocapture
```

Result at `k = 5` (run on 2026-12-14):

- Scored questions: 13 (plus 2 controls)
- `recall@1`: `0.462` (6/13)
- `recall@5`: `0.462` (6/13)
- `mrr@5`: `0.462`
- `zero hits`: 7 (all 7 natural-language questions with stopwords missed with 0
  hits; all 6 keyword queries hit at rank 1)
- `controls`: 2 (`0` with hits)

## Decisions

- **Open via `Service::open` after checking file existence, and document running
  on a copy**: every subcommand in `crates/autobahn-server/src/main.rs` calls
  `Service::open(&url)`, which sets WAL mode and runs `sqlx::migrate!`. Keeping
  `Service::open` means future branches that add FTS/section migrations can
  evaluate a copy of a live database out of the box, while refusing a missing
  `--db` path before opening avoids creating stray empty files. `search-eval`
  itself executes no writes.
- **Validate all expected docs up front via `Service::read_doc`**: checking each
  expected doc before running searches reports every missing or invisible
  expected doc as a question-file error (never a miss) and resolves project
  aliases and lowercase keys to canonical `(customer, project, path)`.
- **Pass `limit = k` to `search_knowledge` and deduplicate hits by distinct
  doc**: passing `k` measures what a caller asking `search_knowledge` for `k`
  hits actually receives (so a future section-level search that fills all `k`
  slots with one wrong doc is not masked by over-fetching), while
  `first_expected_rank` deduplicates by `(customer, project, path)` so repeated
  hits for the same doc do not shift later distinct docs down.
- **Read only `customer`, `project` and `path` from `DocHit`** (`DocKey::from_hit`):
  avoids merge conflicts with Knowledge 2's parallel edits to `search_knowledge`
  and `DocHit`.
- **Keep `fixture_baseline_eval` assertions compatible with future search
  improvements**: asserts structural invariants (13 scored questions, 2
  controls, metric bounds) and prints the report rather than asserting
  `zero_hits > 0`, so Knowledge 2 can merge without editing the test.
- **Require exactly one of `project` or `customer` on each `expect` entry**:
  mirrors `DocScopeArgs` and prevents ambiguous or mismatched scope pairs on
  expected docs.

## Ruled out

- **Opening SQLite read-only without running migrations**: would allow running
  directly on a live database file without touching `_sqlx_migrations` or WAL
  mode, but would fail when evaluating a branch whose new search index depends
  on a new migration against a copy of production data, and WAL databases in
  read-only directories still fail without `-shm`. Reopen if live-database
  evaluation without a copy is needed and schemas stay read-compatible.
- **Over-fetching (`limit = 100`) inside `evaluate`**: would hide a future
  section-level search filling all `k` returned slots with sections of a single
  non-matching doc. Reopen if `search_knowledge` exposes a distinct-doc limit
  separate from its section-hit limit.

## Left to do

- Knowledge 2 (OR matching / stopword handling in `search_knowledge` and
  `fts_query`) and later retrieval changes will re-run `search-eval` on both
  this synthetic fixture and the lead's private live-server question file to
  compare against the baseline.
