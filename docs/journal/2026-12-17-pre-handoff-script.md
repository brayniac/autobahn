---
status: shipped
opened: 2026-12-17
updated: 2026-12-17
task: AB-1242
branch: task/ab-1242
prs: []
---

# Pre-handoff script for workers

Follows
[`2026-12-17-memory-stage1-replay.md`](2026-12-17-memory-stage1-replay.md),
which counted the mechanical reasons reviews rejected workers' attempts. The
owner approved this task on 2026-12-17 in place of the AB-1087 replay.

## Problem

AB-1087 classified 106 past rejections that a script could check: 45 line
width, 13 journal, 12 CHANGELOG, 3 fmt or clippy. The journal rule was already
in `AGENTS.md` for most of them, so another instruction is a weaker fix than a
command that fails. No instruction file stated a line width.

## What landed

- `.autobahn/pre-handoff`: compares the working tree with the merge base of
  `origin/main` (or an argument) and reports every problem. It checks a change
  under `crates/*/src` with no journal change or no `CHANGELOG.md` change; a
  changed journal entry whose `docs/journal/README.md` row is missing or shows
  another status; and `cargo fmt --all -- --check` plus the clippy command read
  from `.rack-ci.toml`, when Rust files changed. A commit message line
  `Journal: not needed, because <reason>` or `Changelog: not needed, because
  <reason>` waives the first two and the script prints the reason.
- `scripts/test-pre-handoff`: a passing and a failing case per check in a
  temporary repository, and a mutation check per check (the check's call is
  removed from a copy of the script and the failing case must stop reporting).
  `.rack-ci.toml` runs it as `[checks.pre-handoff]`.
- `AGENTS.md`: the line-width rule and a "Pre-handoff check" section.
- `TPL_TAIL` in `crates/autobahn-client/src/dispatch.rs`: one sentence telling
  the worker to run `.autobahn/pre-handoff` if the repository has it. The
  template version changed (test `template_version_is_pinned`), and
  `prompt_tells_the_worker_to_run_pre_handoff` covers the sentence.

Only the worker runs the script. The supervisor does not: a worker can edit
the file, and the supervisor holds tokens the worker does not (AB-87).

## Decisions

- Waiver in a commit message, not a file or an environment variable: it is
  part of the branch the reviewer reads, and the script can print it.
- Clippy flags come from `.rack-ci.toml` so the two cannot drift. If the file
  has no clippy line the script uses the workspace default.
- `PRE_HANDOFF_SKIP_CARGO=1` skips the cargo check; the 20-PR run below used it
  because the PRs were not built.

## Ruled out: the line-width check

The check was written (commit 07927fb7: added lines over 80 in markdown and in
Rust `//` comments, judged against the file at the base, skipping tables,
fenced code, headings, link definitions and URL lines) and run over the last 20
merged PRs, each with its first parent as the base:

| Variant | PRs reporting | Lines reported |
| --- | --- | --- |
| Markdown and Rust comments, file wraps if at most 10% of its lines are over 80 | 17 of 20 | 83 |
| Markdown only, 5%, lines that are one link or one code span exempt | 10 of 20 | 19 |

The reports are real lines over 80 that reviews accepted: CHANGELOG entries
(`47987e74`, `4ce409ef`, `16c695db`), journal entries (`ae634243`,
`bf85ac89`, `2af71f53`, `aafb1ce3`) and a README (`9f399fcb`). They are not
false positives against the rule in `AGENTS.md`; they show the rule was not
applied to these PRs. Half of the accepted PRs would have failed, so the check
was removed from the script and its tests. The rule stays in `AGENTS.md`.

Reopen condition: the owner decides the rule is enforced from now on (a width
failure then means the PR is not accepted), or a rule narrower than 80 columns
for prose is written down. The commit above has the working check and its
tests.

## Verification

- `bash scripts/test-pre-handoff`: all cases and the four mutations pass.
- The final script over the same 20 merge commits (base: first parent,
  `PRE_HANDOFF_SKIP_CARGO=1`): 18 print `ok`. `b321de2d` (a change inside a
  test in `crates/researcher/src/judge.rs`) and `93a41d9a` (test-hook
  deadlines in `crates/autobahn-client/src`) report no journal change and no
  CHANGELOG change. Both are the case the waiver line is for, so they are not
  false positives. The fmt and clippy check was not run over those PRs.
- `cargo fmt --all -- --check`, `cargo clippy --locked --workspace
  --all-targets -- -D warnings` and `cargo test --locked -p autobahn-client`.

## Left to do

- Whether the width check returns: see the reopen condition.
- After some weeks of use, count how often reviews still reject for journal,
  CHANGELOG, fmt or clippy.
