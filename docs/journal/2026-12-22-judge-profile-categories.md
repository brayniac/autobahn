---
status: shipped
opened: 2026-12-22
updated: 2026-12-22
task: AB-2348
branch: task/ab-2348
prs: []
---

# Judge only the papers in each profile's categories, as an option

## Goal

`match judge` asked the model about every (paper, profile) pair in its window.
A profile's `categories` were validated and used nowhere else. An instance that
judges on one small machine cannot keep up with that. In one instance's
database, the weekdays 2026-12-14 to 2026-12-18 had 879 to 987 papers each, so
three profiles made about 2,800 requests a day, of which about 290 were in the
profiles' categories. At the 4 to 9 s a request took on a busy laptop, a day
took hours and left no time for a backfill. These counts come from that
instance's database and are not in the tree.

## What landed

- `[judge] profile_categories` in `config.toml`
  (`crates/researcher/src/instance.rs`), false by default.
- `JudgePlan::profile_categories` (`crates/researcher/src/judge.rs`). `pending`
  skips a pair whose paper has no row in `paper_categories` for one of the
  profile's categories, and `window_todo` leaves the same pairs out of the
  run's total.
- `Prompt::categories`, which is not part of the request.

## Decisions

- **Off by default.** An instance that can judge every paper finds relevant ones
  filed under a category its profiles do not list, and an upgrade must not
  change what it judges.
- **Cross-lists count.** A paper is in a category when `paper_categories` has a
  row for it, primary or not. Aliased categories (`cs.SY`, `eess.SY`) are
  stored under both names, so either name matches.
- **Not in the prompt hash.** Verdicts already stored stay valid when the
  setting or a profile's categories change
  (`categories_do_not_change_the_prompt_hash`).
- **With the setting on, a date-range run warns about a profile category no
  paper has.** `profile check` tests only the shape of a name, so `cs.os`
  passes it and would match nothing.
- **`--labels` runs ignore it.** They judge the pairs a person listed.
- **A config key, with no flag.** The choice belongs to the machine an instance
  runs on, and the scripts read the instance's `config.toml` already.

## Ruled out

- Filtering when papers are pulled or harvested: the database would lack
  papers, and a category added to a profile later could not be judged without
  fetching again. Reopen if the size of the database becomes the limit.
- Teaching the pages of `serve` about the setting: they show skipped pairs as
  not judged. Reopen when an instance that sets it also runs `serve`.

## Verification

`cargo test -p researcher`.

- `a_window_can_skip_papers_outside_the_profiles_categories` judges one paper
  per kind (primary, cross-listed, in two of the profile's categories, in the
  other profile's, in neither's, with none) with the setting off and on. It
  checks the requests sent and the count `window_todo` returns. It reads the
  count and not the `runs` row, because a run that ends corrects its total.
- `a_stopped_runs_total_leaves_out_papers_outside_the_categories` reads the
  `runs` row of a run that stops, whose total is not corrected.
- `match_judge_reads_profile_categories_from_the_config` runs the binary with
  and without the key, and checks the warning.
- Each of these, made on purpose, fails a test: dropping the check in
  `pending`, dropping the clause in `window_todo`, counting only primary
  categories in either, passing `false` to `window_todo` from `judge_scope`,
  dropping the warning, and passing `false` from `main.rs`.
