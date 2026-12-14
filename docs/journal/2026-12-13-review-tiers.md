---
status: shipped
opened: 2026-12-13
updated: 2026-12-13
task: AB-149
branch: task/ab-149
prs: [148]
---
# Review tiers: choose review depth from the diff

## Goal

Every worker attempt got the same full review, a fresh Opus agent with every
`cs:review` mandate. Recorded full reviews (26 with usage, AB-39 to AB-192)
cost a median $1.98 notional and 20.5k output tokens each. AB-149 asks for a
deterministic rule that puts low-risk diffs in a cheaper tier, a record of the
tier on each review, and a calibration against past reviews before any default
changes. The owner agreed on 2026-12-11 to build the mechanics behind a
setting; the default changes only when the owner accepts the calibration's
recommendation.

## What was built

- `review_tier` (autobahn-client MCP) and `autobahn-client review-tier`
  (offline CLI), in `crates/autobahn-client/src/review_tier.rs`. Tiers: T0
  mechanical, T1 light (docs and tests outside `src/`), T2 full. Always-full
  rules (paths, identifiers on changed lines of non-doc files, a deleted
  test file, the rules file changing, an earlier reject) are checked first.
  Design: docs/design.md, "Review tiers".
- `.autobahn/review-tiers.toml`: this repository's always-full paths
  (`git.rs`, `complete.rs`, `procs.rs`, `gc.rs`, `service/auth.rs`,
  migrations, the release scripts) and identifiers (push, delete, lock and
  token functions).
- client.toml `[review] tiers` (default false) and `t1_model`.
- `review_attempt`'s `tier` records `prompt_template` `cs:review/t1` or
  `cs:review/t2`; `project_usage.review_templates` rolls reviews up by
  template.
- The T1 brief, `plugins/autobahn-skills/skills/delegate/references/review-t1.md`,
  and the delegate, lead-resume and lead-suspend steps.

## Decisions

- The rules file is read at `base`, and a head that does not contain
  `base` is T2. Review round 1 found the first version, which read the
  file at the merge base of `base` and `head`, let a head branched before
  the file existed read only the defaults (`light_docs` true) and get T1
  for docs. A change that edits the file is T2 and its edit does not apply
  to its own diff; a `base` older than the file still reads only the
  defaults, so the caller must pass the attempt's real base. Tested by
  `review_tier::tests::rules_are_read_at_base`.
- The diff's changed lines are read with explicit `a/` and `b/` prefixes
  and `core.quotePath=false`, and the patch parser strips git's trailing tab
  and unquotes C-quoted names. A text file whose `--numstat` line count does
  not match the lines found for it gives T2 ("changed lines of X could not
  be read"). Review round 1 found a test file named with a space adding
  `force_push();` was T1. Tested by
  `review_tier::tests::unusual_paths_keep_their_changed_lines` and
  `unreadable_lines_fail_closed`.
- Every diff is read with `--text` and the patch with default context.
  Review round 2 found two holes in the line-count check: a test file made
  binary by a `.gitattributes` the change adds (or by a NUL byte) was
  skipped as binary, so `force_push();` in it gave T1; and a `--unified=0`
  patch can align hunks differently from `--numstat`, which made 998c81f's
  CHANGELOG (110 lines by numstat, 108 in the patch) a false T2. Tested by
  `binary_marked_files_keep_their_changed_lines` and
  `a_changelog_rewrite_is_read_whole`.
- `list_attempts` returns at most 100 attempts
  (`crates/autobahn-server/src/service/training.rs`, `LIMIT 100`). A task
  with that many gives T2 rather than paging, since no task has come near
  it. Reopen if `list_attempts` gains paging.
- Identifiers are case-sensitive substrings, not regexes: no new dependency,
  and the list is names from this repository. They apply to test files as
  well as code, since a test-only diff is the T1 case they can change.
- A test file under `src/` (for example `web/src/**/*.test.ts`) is T2, as
  the task says "no `src/`". Reopen if web test-only diffs turn out common.
- T0 records no tier of its own: without the owner's waiver it is reviewed
  at T1 and recorded as `cs:review/t1`. `review_attempt` refuses `tier: T0`.
- The mutation test `every_always_full_entry_decides_the_tier` found
  `migrations/**` redundant with `**/migrations/**` (and `tests/**` with
  `**/tests/**`); the redundant defaults were removed.
- `light_docs` (rules file, default true) was added after the calibration
  rather than changing the built-in rule, because the task's acceptance
  asks for docs-only to give T1 by default. Tested by
  `review_tier::tests::light_docs_false_makes_a_doc_t2`.

## Calibration

Full report: the autobahn doc `decisions/2026-12-13-review-tiers`. The
data was collected in a scratch directory and is not in the tree. The
numbers below are from that doc.

- Method: blind T1 re-runs by fresh Opus 5.5 subagents of 8 past attempts:
  AB-133, AB-140, AB-46, AB-48, AB-86, AB-145, AB-178 and AB-143 round 1.
  Each reviewer got the T1 brief, the task body, the worker's handoff and
  a worktree at the head. Gates were cut to `cargo fmt --check` and the
  changed test files.
- Misses of a blocking finding, one run each:
  - AB-48 (design doc), AB-46 (journal and process docs) and AB-140 (test
    plus a journal whose conclusion was unsupported): T1 accepted all three,
    and the full review had rejected each.
  - AB-143 round 1 (T2 by rule, `src/` changed): T1 missed the
    phase-dependent silent pass at 905 and 925 ms, after trying offsets 0,
    300, 600 and 900 ms.
- Hits: AB-133 (test only; T1 found the corruption the full review found,
  by running the acceptance mutation). AB-86 (doc citing code): the verdict
  matched, with 2 of the 5 findings. The AB-145 and AB-178 accepts agreed.
- Cost, notional:
  - T1 median $0.47 and 5.5k output tokens over 8 runs;
  - full reviews median $1.98 and 20.5k output tokens over the 26 with
    recorded usage. These are different attempts, except AB-140: full
    review $1.60, T1 $0.49.
- Consequence: docs fail T1 by the task's rule, so `.autobahn/review-tiers.toml`
  sets `light_docs = false`. T1 here is test files outside `src/` only.
- Tier counts with those rules:
  - main, 2026-11-25 to 2026-12-13: T0 14, T1 2, T2 166 (T1 22 with docs
    light);
  - attempts: T1 4 of 263 (18 with docs light).
- Recommendation to the owner: keep `[review] tiers` off. About $10 a
  month notional is at stake, and the test-only evidence is 3 attempts.

Measured: every verdict and usage figure above comes from one run per
attempt. Not measured: a T1 review on a smaller model, and T1's full gate
cost.

## Ruled out

- Regex identifiers: reopen if a substring list produces false T2s that a
  word boundary would avoid. Over the last month's merged changes, the
  identifier rule moved no doc-and-test-only change to T2 ("Calibration").


## Outcome

Shipped in #148 with `[review] tiers` off. On 2026-12-13 the owner accepted
the recommendation to keep it off; the decision is recorded in the
autobahn doc `decisions/2026-12-13-review-tiers`. Reopen when test-only
attempts pass about 10 a month, or when a T1 review on a smaller model
(`t1_model`) has been calibrated.

## Left to do

Nothing until a reopen condition holds: test-only attempts at about 10 a
month, or a calibrated T1 review on a smaller model (`t1_model`).
