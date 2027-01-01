---
status: shipped
opened: 2027-01-01
updated: 2027-01-01
task: AB-4298
branch: task/ab-4298
prs: []
---

# Reviewers check where a test's expected values come from

## Goal

Add one review step for tests that assert a fault as expected. The AB doc
`research/ab-3711-fault-enforcing-tests` (arXiv 2610.11835, reading task
AB-4018) reports that, on faults a project's suite misses, 8.4-16.9% of the
tests Claude Haiku 4.5 generated passed on the faulty code and failed on the
correct code, and that 37-57% of those expected an exception. Such a test
fails on the base and passes on the branch, and it fails when the behaviour is
broken, so neither "seen failing on base" nor the mutation check of
`plugins/autobahn-skills/skills/delegate/references/review-t1.md` step 2
should find it. That is an inference in the research doc; the paper tested
neither check.

## What shipped

autobahn-skills 0.4.32
(`plugins/autobahn-skills/.claude-plugin/plugin.json`,
`.antigravity-plugin/plugin.json`):

- `plugins/autobahn-skills/skills/delegate/SKILL.md`, section 2 step 3 (the
  T2 path, after running How to verify and the acceptance criteria): trace
  each asserted value of an added or changed test to the task body, the
  acceptance criteria, a project doc or a hand derivation, tests that expect
  an error first. A value only the new code supports is a finding, blocking
  when it contradicts the task text, else a question to the worker. An edited
  or deleted test that existed at the base is checked against the task body
  (the test was wrong, not the code), and the handoff should say why it
  changed.
- `references/review-t1.md` step 2: the same check after the mutation runs,
  worded for a diff with no code change ("only the code under test
  supports"), with one sentence on why mutation does not catch such a test.
  The heading becomes "Mutation-check every changed or added test and trace
  its values", so the brief still does "three things and nothing else".

Verification: `cargo test --locked -p autobahn-client --test skill` passes;
`.autobahn/pre-handoff` clean.

## Decisions

- The SKILL.md text is a paragraph inside step 3, not a new step 4. Other
  skills cite delegate section 2's step numbers (`research/SKILL.md` steps 4,
  5 and 6; `lead-resume/SKILL.md` step 4; `attempt-groups.md` step 5), and
  renumbering would break those references.
- `review_tier` and the worker prompt are unchanged, as the task asks.

## Effect unmeasured

Whether reviewers who follow this step catch more fault-enforcing tests is
untested, here and in the paper (the research doc's "Limits"). The
measurement that would refute it: planted copies of changes, each with a small
defect and a test that asserts the defect as expected, reviewed by reviewers
with the step and by reviewers without it. If those with the step catch no
more than those without, the step does not help and should be removed. See
`docs/journal/2026-12-02-review-panel-experiment.md` for an earlier
planted-defect setup.

## Ruled out

- Measuring AB's own rate of fault-enforcing tests before adding the step.
  The research doc dropped it: it needs fault injection and test generation at
  scale, and its result would not change a step this cheap. Reopen if the
  step's review cost turns out to be material.

## Left to do

- Run the planted-copy measurement above.
