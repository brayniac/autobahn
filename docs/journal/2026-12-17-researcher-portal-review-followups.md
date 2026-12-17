---
status: shipped
opened: 2026-12-17
updated: 2026-12-17
task: AB-567
branch: task/ab-567
prs: []
commits: [7bdc229, a7b3b8e, 47b1adb]
---

# researcher portal follow-ups: strict %XX decoding, one bad matches row

Follow-up to the review of the portal's volume heatmaps and flag table
(brayniac/researcher#36, in a private repository), on top of the AB-553
import of the tool as `crates/researcher`.

## Goal

Fix the non-blocking review findings in `researcher serve`'s progress
pages (`crates/researcher/src/portal.rs`) and the tool's README: lenient
percent-decoding, one malformed `matches` JSON row failing the whole page,
and wording (heading and README).

## What landed

- **Strict `%XX` decoding** (`decode`, `crates/researcher/src/portal.rs`):
  the old code used `u8::from_str_radix`, which accepts a leading `+`, so
  `%+1` decoded to byte 0x01 and answered 200, and `%00` put a NUL into
  the `q` input. `decode` now requires exactly two ASCII hex digits after
  `%` and rejects a decoded NUL byte; both answer 400. `decode` is shared
  with `papers.rs` and `api.rs`, so every query name and value on `/`,
  `/papers` and `/api/v1` gets the same strictness (`%+1`, `%0`, `%zz`,
  `%00` each answer 400 on `/`; `q=%2B1`, a valid encoding of a literal
  `+`, still answers 200).
- **One bad `matches` row no longer fails the page** (`flags`): a
  judgement row whose `matches` is not a JSON array of strings is skipped.
  `flags` returns the count; it logs one `tracing::warn!` per call with the
  count and the paper id, profile and parse error of the first skipped
  row. `/` and `/day/<date>` show "N flag(s) left out: unreadable
  `matches`". `/api/v1/overview` and `/api/v1/day/{date}` use the same
  function and now also skip such a row, silently: no field was added to
  them. All four routes answered 500 before.
- **Wording**: the papers heatmap heading is "Papers per submission day"
  (it counts papers by v1 submission day, not by ingest), in the portal
  (`portal.rs`), in the web UI (`web/src/pages/Research.svelte`, with the
  rebuilt `web-dist`) and in `docs/research-portal.md`; the README's
  task-ref sort description says project prefix first, then number
  (`ref_key` sorts `(prefix, number, ref)`).

## `/?weeks=156` timing

Synthetic database in a temporary directory, created with the crate's own
schema (release `researcher` binary opened it, schema 12): 1,080,000 rows
in `papers`, `submitted` spread evenly over ten years, no judgements and
12-byte abstracts. Release build, served with the example profiles and
`--model test/model`, three timed requests: 0.160 s, 0.135 s, 0.133 s.
That database has no judgements and tiny abstracts, so 0.13 to 0.16 s is a
lower bound. The README records 2.2 to 6.4 s for `/?weeks=156` on a copy
of a real database under load. The review measured a median of 0.70 s
(0.55 to 1.34 s, 8 requests) with 1,200-byte abstracts and 165,000
judgements. The `weeks` cap stays at 156. The database and the generator
were not committed.

## Ruled out

- A cap on `until` (9998-12-31, answering 400 above it). The first attempt
  added it because on 9999-12-31 the upper bound formatted as
  `+10000-01-01~`, below every stored `submitted`. Commit 4d1723b1 had
  already fixed that: the bound is `{until}~`, with no date arithmetic, and
  `/?until=9999-12-31` counts a paper and a flag of 9999-12-30
  (`until_the_last_day_counts_the_day_before` in `tests/portal.rs`).
  Reopen if the bound goes back to date arithmetic.
- Raising or lowering the `weeks` cap on the strength of the synthetic
  timing: it is a lower bound (see above). Reopen if `/?weeks=156` on a
  database with judgements and real abstracts is measured and found slow.
- Skipping malformed `matches` rows in `api.rs` and `digest.rs` too: out of
  scope for this change, which covers the four routes that share `flags`.
  Reopen if a user reports a failure from `/api/v1/papers/{id}`,
  `/api/v1/digest` or the digest.

## Verification

`cargo fmt --all -- --check`, `cargo clippy --locked --workspace
--all-targets -- -D warnings`, `cargo test --locked -p researcher`,
`bash crates/researcher/tests/scripts.sh` and `scripts/ci-web.sh` all
pass. The new tests were mutation-checked: lenient decode, NUL allowed, the
old heading, date arithmetic in the upper bound, no "left out" line, and
counting a malformed row of an old prompt each fail one.

## Left to do

- `api.rs` (two places) and `digest.rs` still fail on a malformed
  `matches` row.
