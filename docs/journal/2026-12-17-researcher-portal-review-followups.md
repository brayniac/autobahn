---
status: shipped
opened: 2026-12-17
updated: 2026-12-17
task: AB-567
branch: task/ab-567
prs: []
commits: [7bdc229]
---

# researcher: portal review follow-ups — strict %XX decoding, until cap, one bad matches row

Follow-up to the review of the portal's volume heatmaps and flag table
(brayniac/researcher#36), on top of the AB-553 import of the tool as
`crates/researcher`.

## Goal

Fix five non-blocking review findings in `researcher serve`'s progress
pages (`crates/researcher/src/portal.rs`) and the tool's README: lenient
percent-decoding, a far-future `until` that zeroed every count, one
malformed `matches` JSON row failing the whole `/` page, and wording
(heading and README).

## What landed

- **Strict `%XX` decoding** (`decode`, `crates/researcher/src/portal.rs`):
  the old code used `u8::from_str_radix`, which accepts a leading `+`, so
  `%+1` decoded to byte 0x01 and answered 200, and `%00` put a NUL into
  the `q` input. `decode` now requires exactly two ASCII hex digits after
  `%` and rejects a decoded NUL byte; both answer 400. `decode` is shared
  with `papers.rs` and `api.rs`, so `/papers` and the JSON API get the
  same strictness (verified: `%+1`, `%0`, `%zz`, `%00` each answer 400 on
  `/`; `q=%2B1`, a valid encoding of a literal `+`, still answers 200).
- **`until` capped at 9998-12-31** (`parse_days_query`): on 9999-12-31
  the exclusive upper bound `before` formatted as `+10000-01-01~`, which
  sorts below every stored `submitted` string and made every count 0.
  An `until` past the cap answers 400; the cap's edge, 9998-12-31, is
  accepted (unit test in `src/portal.rs`, HTTP test in `tests/portal.rs`).
- **One bad `matches` row no longer fails `/`** (`flags`): a judgement
  row whose `matches` is not a JSON array of strings is skipped, counted,
  and logged as a warning (`tracing::warn!`), the way `harvest.rs` and
  `atom_fetch.rs` skip unparseable rows. No other reader of `matches` in
  the crate skips bad rows: `api.rs` (two places) and `digest.rs`
  propagate the error, so one bad row still fails `/api/v1/papers/{id}`,
  `/api/v1/digest` and the digest for that pair. Left as is; the task
  scoped the finding to `/`.
- **Wording**: the papers heatmap heading is now "Papers per submission
  day" (it counts papers by v1 submission day, not by ingest); the
  README's task-ref sort description now says project prefix first, then
  number (`ref_key` sorts `(prefix, number, ref)`). The README also
  documents the new 400s. The web UI's `Research.svelte` has its own
  "Papers ingested per day" heading; out of scope here.

## `/?weeks=156` timing (item 6)

Synthetic database in a temporary directory, created with the crate's own
schema (release `researcher` binary opened it, schema 12): 1,080,000 rows
in `papers`, `submitted` spread evenly over ten years, no judgements.
Release build, served with the example profiles and `--model test/model`,
three timed requests: 0.160 s, 0.135 s, 0.133 s. Well under 1 s, so the
`MAX_WEEKS` cap stays at 156. The database and the generator were not
committed.

## Ruled out

- Bumping `MAX_WEEKS` or the `weeks` cap: the synthetic 1.08M-row
  measurement put `/?weeks=156` at 0.13–0.16 s, far under the ~1 s bar.
- Skipping malformed `matches` rows in `api.rs` and `digest.rs` too: the
  finding was scoped to `/`; the JSON API's error envelope surfaces the
  bad row instead of hiding it. Reopen if a customer reports a 500 there.

## Verification

`cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --
-D warnings`, `cargo test -p researcher` and
`bash crates/researcher/tests/scripts.sh` all pass. Each of the four
behavior changes was mutation-checked: reverting it (lenient decode, NUL
allowed, no `until` cap, `matches` parse error propagated) fails the new
tests.

## Left to do

- The web UI heading in `web/src/pages/Research.svelte` still says
  "Papers ingested per day".
- `api.rs` and `digest.rs` still fail on a malformed `matches` row.