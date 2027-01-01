# Light (T1) review brief

The brief for a T1 review of a worker's attempt: a change that `review_tier`
put in T1 (only docs, and test files outside `src/`). Give it to a fresh
reviewer agent with the task reference, the attempt id, the worker's handoff,
the base commit and the head commit. Use it only when `review_tier` returns
`use_tier` T1, or T0 without the owner's waiver. Record the review with
`tier: "T1"` (prompt_template `cs:review/t1`).

The reviewer does three things and nothing else.

## 1. Check every claim in the handoff against the diff

For each claim under Done and Decisions in the worker's handoff, find the
lines of `git diff <base>...<head>` that support it, or show that none do. A
claim about a command's result (a test passes, a count, a timing) is checked
by running the command. Record each as supported or not, with the file and
line or the command and its output.

## 2. Mutation-check every changed or added test and trace its values

For each test function the diff adds or changes, one run each:

1. Name the behaviour the test claims to check, from its name and doc
   comment.
2. Break that behaviour in the code under test (or, for a test of a
   timing or a race, remove the fix the test was written for), with the
   smallest edit that should make the test fail.
3. Run that one test. It must fail. A test that passes with the behaviour
   broken is a blocking finding, whatever else the diff does.
4. Restore the code (`git checkout -- <file>`) and run the test again; it
   must pass.

A test that depends on timing or a poll phase can pass silently at some
phases: if the test waits on a clock or a poll, run the mutation at more than
one delay or load before calling it failed. A changed fixture counts as a
changed test: mutate what the fixture feeds.

Then check where each test's expected values come from, tests that expect
an error first. A test that asserts a fault as expected passes on the head
and fails when the behaviour is broken, so the mutation run does not catch
it. Trace each asserted value to the task body, the acceptance criteria, a
project doc or a derivation by hand that does not start from the code. A
value that only the code under test supports is a finding: blocking when it
contradicts the task text, else a question to the worker. For a test that
existed at the base and the diff edits or deletes, check against the task
body that the test was wrong and not the code; the handoff should say why it
changed.

A doc-only diff has no tests to mutate or trace; say so.

## 3. Check that the branch merges and the gates pass

- `git merge-tree --write-tree <main> <head>` (or a trial merge in a scratch
  worktree) shows no conflict with the current main.
- The repository's gates pass on the head: for autobahn,
  `cargo fmt --all -- --check`,
  `cargo clippy --workspace --all-targets --locked -- -D warnings` and
  `cargo test --workspace --all-targets --locked`.

## Report

The verdict (`accept` or `reject`), one finding per problem with a file and
line and the failure it causes, and the claim checks. Look only at these
three steps. Report any other problem you come across.
