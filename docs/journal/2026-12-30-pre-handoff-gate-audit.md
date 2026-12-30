---
status: shipped
opened: 2026-12-30
updated: 2026-12-30
task: AB-3051
branch: task/ab-3051
prs: []
---

# Pre-handoff gate audit: findings, waivers and gate edits

Follows [`2026-12-17-pre-handoff-script.md`](2026-12-17-pre-handoff-script.md).
Its "Left to do" asks for a count of how often reviews still reject for the
journal, the CHANGELOG, fmt or clippy. The task came from the tracker doc
`research/ab-2339-verification-stopping` ("What to try", item 1). The full
results, with the command or query behind each number, are in the tracker doc
`experiments/ab-pre-handoff-gate-audit`. This entry records the outcome and
the decisions. No code changed.

## Outcome

- Scope: reviewed attempts in the autobahn repository created on or after
  2026-12-01 (579). The split is on `prompt_template_version`, and only
  `cd3008f1...` (4e66c8b) and `fee9054a...` (f1cd85d) carry the pre-handoff
  sentence. The version before them, `37c9b29a...`, was still in use until
  2026-12-23, so a split on the merge date would have been wrong.
- Review findings on what the script checks, per attempt with commits: 26/364
  before, 0/102 after. The difference is 2.9 to 10.3 points (95%). The after
  side has about 20% power to detect a halving, so there is no verdict on
  whether the gate binds. For Opus alone the figures are 4/151 and 0/71, and
  that interval includes zero. Local and Gemini workers made 85 of the 364
  attempts before and 1 of the 102 after.
- The script's own docs checks, re-run on each attempt's head: 75/364 heads
  fail before and 0/102 after.
- Waivers on main since 2026-12-17: 42 lines. 8 hold, 28 are unnecessary
  (the branch had the entry anyway) and 6 do not hold under the task's
  definition. Those 6 are on a README-only change and a journal-only change,
  where the gate asks for nothing. 9 lines came from worker commits.
- Gate edits: only AB-1242's own two attempts changed `.autobahn/pre-handoff`
  or `scripts/test-pre-handoff`. Every attempt's commits could be fetched.
- Neither refuting result in AB-3051 was met. The rate refutation got no
  verdict.

## Decisions

- A finding was counted only when the script's check also fails on that
  attempt's head (fmt and clippy were taken as written). Findings on an
  entry's content, a row's text or order, or a CHANGELOG entry that is
  incomplete are not what the script checks. Counting them gives 45% before
  and 47% after.
- The headline denominator is attempts with commits. Of the 199 attempts
  after, 97 are tracker-only work with no commits, against 16 of 380 before.
- Waiver authorship: a branch commit inside some attempt's `base..head` range
  counts as the worker's. Any other commit is taken to be the lead's.

## Ruled out

- The AB-1087 counts as the baseline. They count tasks rather than attempts,
  span several projects, and have no denominator. The task excluded them.
- A date split. The client lagged the merge by up to six days (above).
  Reopen only if `prompt_template_version` stops being recorded.

## Left to do

- Re-run the count once the after side has more attempts with commits.
  Against the fixed 364 before, a simulated halving is detected 51% of the
  time with 300 after, 59% with 400 and 70% with 600. The before side cannot
  grow, so 80% is out of reach. Split by model, since the model mix changed.
- The 28 unnecessary waivers mostly come from the lead adding a waiver to each
  review-fix commit on a branch that already has the entry. The waiver is read
  only when the whole branch lacks the change, so these lines do nothing. A
  sentence in the lead skills could stop the habit. It has not been filed.

## Verification

The numbers can be reproduced with the steps and scripts in the
"How to reproduce" and appendix sections of
`experiments/ab-pre-handoff-gate-audit`.
