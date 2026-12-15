---
status: shipped
opened: 2026-12-15
updated: 2026-12-15
task: AB-574
branch: main-6b216818-63608-8-d51657b7
prs: []
---
# `match labels --from-feedback` turns the answers into a labels file

Status: shipped with this branch. `researcher match labels
--from-feedback` writes the answered pairs in the `feedback` table as a labels
file for `match eval --labels`: one `<paper id> <profile> <yes|no>` line per
(paper, profile) pair, the pair's latest answer that is not `none`. It is step
2 of the feedback design ("Using the answers",
`crates/researcher/docs/design-feedback.md`), build-order step 3.

## Goal

Close the feedback loop. A lead answers research flags (a task answer, a web
form answer, or after AB-566 an accepted/declined proposed flag), and those
answers are the ground truth for measuring the judge. `match eval --labels`
already reads a labels file (`judge::parse_labels`, `crates/researcher/src/judge.rs`);
this command produces one from the `feedback` table, so the answered pairs can
be scored without a manual step. `match post` and `match feedback` (the
dependencies that fill `feedback`) have shipped (AB-553, AB-566).

## What landed

- `post::feedback_labels(db) -> Result<Vec<judge::Label>>`
  (`crates/researcher/src/post.rs`): the query that picks, per (paper, profile)
  pair, the latest answer that is not `none`.
- `MatchCommand::Labels { from_feedback }` and its dispatch arm
  (`crates/researcher/src/main.rs`): `match labels --from-feedback` prints the
  labels to stdout; without the flag it bails, since the `feedback` table is the
  only source so far.
- Tests: `post::tests::feedback_labels_take_the_latest_non_none_answer`
  (`crates/researcher/src/post.rs`) and
  `instance::match_labels_from_feedback_feeds_match_eval`
  (`crates/researcher/tests/instance.rs`).
- `crates/researcher/README.md` ("Posting flags to autobahn"), this entry, the
  journal index.

## Decisions

- The query lives in `post.rs`, which owns the `feedback` table, and is `pub` so
  the integration tests reach it. It is a window function: `row_number() OVER
  (PARTITION BY paper_id, profile ORDER BY answered_at DESC)` over `FROM feedback
  WHERE answer != 'none'`, outer `WHERE rn = 1`, ordered by paper then profile.
  That gives "the latest answer that is not `none`" per pair; a pair whose every
  answer is `none` gets no line. Window functions are already used in the crate
  (`SEQ_SCHEMA`, `crates/researcher/src/db.rs`).
- The labels go to stdout, so the command composes:
  `match labels --from-feedback > labels.txt` then `match eval --labels
  labels.txt`. The task gives no output path, and stdout keeps the command
  testable (see Ruled out).
- `--from-feedback` is required; without it the command bails ("match labels
  reads only the feedback table for now; pass --from-feedback"), leaving room for
  other sources later.
- The e2e test feeds the labels through `match eval --labels` (criterion 1), and
  asserts the exact label lines, so the format stays in step with
  `judge::parse_labels`.

## Ruled out

- An `--out FILE` flag to write the labels in place. The task gives no output
  path, and stdout keeps the command composable and testable. Reopen if a
  reviewer wants the file written in place.

## Verification

- `cargo test -p researcher`: all tests pass, including
  `post::tests::feedback_labels_take_the_latest_non_none_answer` and
  `instance::match_labels_from_feedback_feeds_match_eval`.
- Mutation-checked both behaviours the unit test covers: flipping
  `ORDER BY answered_at DESC` to `ASC` made the test fail (the later answer no
  longer wins), and removing `WHERE answer != 'none'` made it fail (an all-`none`
  pair got a line). Both were restored and the test passes.
- `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D
  warnings`, `bash crates/researcher/tests/scripts.sh`: all pass. `GIT_CONFIG_*`
  unset for the test runs.

## Left to do

- Build-order steps 4 to 8 of `crates/researcher/docs/design-feedback.md` (the
  papers list and search page, `runs` and the rest of the progress page, the
  digest/paper/feedback pages with the web feedback form, the recall sample, the
  LAN move) are separate tasks.