---
status: shipped
opened: 2026-12-15
updated: 2026-12-15
task: AB-1077
branch: task/ab-1077
prs: []
commits: []
---

# Writing a labels file from the leads' answers

Related: `crates/researcher/docs/design-feedback.md` ("Using the answers",
step 3 of its build order) and `2026-12-14-research-flags.md` for where the
answered tasks live.

## Goal

`match eval --labels` takes hand labels, so the answers `match feedback`
records in the `feedback` table could only be measured by retyping them. Write
them out as a labels file, one `<paper id> <profile> <yes|no>` line per
answered pair, so a judge or profile change is measured against what the leads
said.

## What shipped

- `post::answered_labels` (`crates/researcher/src/post.rs`) picks one answer
  per `(paper_id, profile)` pair in SQL: `row_number() OVER (PARTITION BY
  paper_id, profile ORDER BY answered_at DESC, rowid DESC)` over the rows with
  `answer <> 'none'`, the survivors ordered by profile then paper id. An answer
  that is none of `relevant`, `not-relevant` or `none` fails the command.
- `judge::render_labels` (`crates/researcher/src/judge.rs`) sits next to
  `parse_labels`, with a test that renders and parses the same text, so the
  writer and the reader cannot drift apart.
- `researcher match labels --from-feedback [--out FILE]`
  (`crates/researcher/src/main.rs`): `--out` writes via `digest::write_file`
  (creating its directory, writing a temp file beside it, refusing an existing
  file) and reports the count on stderr; without it the lines go to stdout.
  `--from-feedback` is required, so a missing source is an error rather than an
  empty file.
- README "Matching", `docs/design-feedback.md` (status, "Using the answers",
  build order item 3) and a `CHANGELOG.md` entry. `crates/researcher/Cargo.toml`
  goes to 0.9.3 with `Cargo.lock`.
- No script, unit or timer: the file is written when something is being
  measured, not on a schedule.

## Decisions

- `none` is a task that answered nothing, not a retraction. `run_feedback`
  writes it for a canceled task, a task with neither label or both, and a task
  autobahn has lost. A pair can also have an answer from another source, and a
  later `none` from its task must not replace that answer; a pair whose answers
  are all `none` gets no line.
- Two answers of one pair are possible: `posted` has one row per pair and no
  second task is created for a pair already answered, so a re-answer comes from
  another source, the design's web form or a hand-written row. `answered_at` is
  cut to the second (`rfc3339`), so `rowid` breaks ties and the file does not
  depend on the order SQLite returns rows in.
- Answers naming a profile with no profile file are left out, and the count and
  the profile names go to stderr, because `match eval` refuses the whole file
  when one label names a profile it cannot load (`labels_for`,
  `crates/researcher/src/main.rs`): a removed profile would otherwise make the
  command unusable. A profiles directory with no profile file in it at all is
  the wrong directory, so `judge::load_prompts` fails there rather than
  silently writing a file of nothing but left-out answers.
- Ordered by profile, then paper id, so that `match judge --labels` (which
  sends pairs in file order) keeps one profile's system prompt cached rather
  than alternating profiles.
- `--out` refuses an existing file (using `digest::write_file`, as `match
  digest --out` does), because a labels file may be edited by hand and a
  failed write must not truncate an existing file.

## Ruled out

- Treating a later `none` as the pair's label, or as a retraction that drops
  the pair from the file. Rejected for the reason above: it reports a lead's
  answer as absent whenever a task merely answered nothing. Reopen if
  `feedback` gains an answer value that means "no longer relevant".
- Writing every answer and letting `match eval` reject the file. Rejected
  because a removed profile would break the command rather than cost one
  label; its answers are named on stderr, so nothing is dropped quietly.
  Reopen if leads want removed profiles measured too, which needs the profile's
  prompt kept around.
- `match eval --from-feedback`, reading the answers without an intermediate
  file. Rejected: the same answers feed `match judge --labels`, which takes a
  file, and a file is what labels are edited and kept as. Reopen if
  hand-editing turns out to be rare.

## Verification

- `cargo fmt -p researcher -- --check` — pass
- `cargo clippy --locked -p researcher --all-targets -- -D warnings` — pass
- `cargo test --locked -p researcher` — pass (148 lib, 3 bin, 64 autobahn,
  9 contract, 6 gcs, 7 instance with 1 ignored, 3 labels, 65 oai, 25 portal,
  1 stats, 8 stream)
- `bash crates/researcher/tests/scripts.sh` — pass (`all script tests passed`)
- Mutation-checked `answered_at DESC -> ASC`, `rowid DESC -> ASC`, removing
  `WHERE answer <> 'none'`, `ORDER BY profile, paper_id -> paper_id, profile`,
  and replacing `digest::write_file` with `std::fs::write`; each failed the
  corresponding test.

## Left to do

- The rest of "Using the answers": quoting a change against the noise floor of
  the same configuration run several times, and the recall sample
  (`docs/design-feedback.md`, "Recall sample").
- The web feedback form (design step 6), which is what makes a second answer of
  one pair ordinary.
