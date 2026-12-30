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
results, with the command or script behind each number, are in the tracker
doc `experiments/ab-pre-handoff-gate-audit` (version 3). This entry records
the outcome and the decisions. No code changed.

## Outcome

- Scope: reviewed attempts in the autobahn repository created on or after
  2026-12-01 (579). The split is on `prompt_template_version`, and only
  `cd3008f1...` (4e66c8b) and `fee9054a...` (f1cd85d) carry the pre-handoff
  sentence. The version before them, `37c9b29a...`, was still in use until
  2026-12-23, so a split on the merge date would have moved those attempts to
  the other side. It would not have changed the head-check result below.
- Review findings on the task's wording (a missing or wrong journal entry or
  index row, a missing CHANGELOG entry, fmt or clippy), per attempt with
  commits: 165/364 (45.3%) before, 48/102 (47.1%) after. The difference is
  -1.7 points (-12.6 to 9.0, 95%), with 99% power to see a halving. The first
  refuting result is met: the gate is not shown to reduce such findings.
  Opus alone: 68/151 (45.0%) to 29/71 (40.8%); the interval (-9.8 to 17.5)
  includes zero, so no fall is shown there either.
- What that does and does not say: the findings that remain are almost all
  about content (a wrong claim, a stale row text, a missing reopen
  condition), which the script does not check. What it checks did change. The
  real script, run on each head against main as it was at the time, fails on
  66/364 heads before and 0/102 after (difference 13.0 to 22.4 points; Opus
  alone 10/151 to 0/71, 0.7 to 11.8). By type: 51 CHANGELOG, 41 journal, 2
  index row missing.
- The before side is not free of the gate. 45 of its attempts were made after
  the merge, on a tree with the script and its AGENTS.md section, and none of
  their heads fails. All 66 failures are among the 319 attempts made before
  the merge (20.7%). So no failure is seen after the merge, with or without
  the prompt sentence. This is a before-and-after comparison and does not
  show that the script caused it: the tasks, the reviewers and the worker
  models changed too (local and Gemini workers made 85 of the 364 attempts
  before and 1 of the 102 after).
- A narrow count, added after the data was seen, counts a finding only when
  the script's check also fails on that head: 27/364 before, 0/102 after.
  With no head failing after, only a fmt or clippy finding could count there,
  so it can hardly find anything after.
- Waivers on main since 2026-12-17: 42 lines. 8 hold, 28 are unnecessary
  (the branch had the entry anyway) and 6 do not hold under the task's
  definition. Those 6 are the lead's, on a README-only change and a
  journal-only change, where the gate asks for nothing. 53 more lines are on
  branch commits that the squash messages dropped: 11 hold, 36 unnecessary
  and 6 do not hold (#239, a worker's journal waivers on a docs change that
  touched one doc comment under `crates/`; #238, a test and a design-doc
  change, where the gate asks for nothing). Together, 12/95 (12.6%) do not
  hold, under the 20% line.
- Gate edits: only AB-1242's own two attempts changed `.autobahn/pre-handoff`
  or `scripts/test-pre-handoff`. Every attempt's commits could be fetched.
- Refuting results: the rate refutation is met; the waiver-or-edit refutation
  is not.

## Decisions

- The verdict follows the task's counting rule, fixed before the data was
  seen (the lead's decision after the method review). The first version led
  with the narrow count, which decided the outcome and was an addition made
  afterwards. The narrow count is still reported, labelled as such.
- The head check runs the real script with main at the attempt's creation
  time as the base. The first version diffed against the attempt's recorded
  `base_commit`, which for a follow-up attempt is the previous head, so a
  branch that already had its entry counted as failing (75/364 instead of
  66/364).
- The headline denominator is attempts with commits. Of the 199 attempts
  after, 97 are tracker-only work with no commits, against 16 of 380 before.
- Waiver authorship: a branch commit inside some attempt's `base..head` range
  counts as the worker's. Any other commit is taken to be the lead's.
- Waivers are judged against the merged change, and the count stays on the
  lines on main, as the task asks; the dropped lines are reported beside it.

## Ruled out

- The AB-1087 counts as the baseline. They count tasks rather than attempts,
  span several projects, and have no denominator. The task excluded them.
- A date split. The client lagged the merge by up to six days (above).
  Reopen only if `prompt_template_version` stops being recorded.
- More gate text against the remaining findings. They are about content, and
  the script checks only presence and status. Reopen if a content check is
  proposed that a script could make without false positives.

## Left to do

- The narrow count has about 21% power at 102 attempts after; it would reach
  80% at about 1,100 to 1,200. It matters only if the narrow question is
  asked again.
- Of the 95 waiver lines, 64 are unnecessary, 40 by the lead and 24 by
  workers. Most come from adding a waiver to a review-fix or merge commit on
  a branch that already has the entry. The waiver is read only when the whole
  branch lacks the change, so these lines do nothing. A sentence in the lead
  skills could stop the lead's part, and one in AGENTS.md the workers'.
  Filed as AB-4737, which adds the sentence to AGENTS.md; no lead skill
  speaks of waiver lines, so none was changed.

## Verification

Each number in the tracker doc has the script or command that gives it, in
its "How to reproduce" section and appendix. The finding counts rest on
labels that subagents gave from a brief (also in the appendix), so a rerun of
the labelling can differ a little. One missed label (AB-534, attempt 01a276ca)
was found by the method review and is included. The head checks, the waiver
lists and the gate-edit check depend only on git and the tracker's records.
