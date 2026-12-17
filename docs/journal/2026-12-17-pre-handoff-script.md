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

AB-1087 classified 106 past rejections, over several projects, that a script
could check: 45 line width, 13 journal, 12 CHANGELOG, 3 fmt or clippy. The
journal rule was in the instruction files of most of those tasks, so another
instruction is a weaker fix than a command that fails. The instruction files
that could be read for the line-width tasks stated no width.

## What landed

- `.autobahn/pre-handoff`: compares the working tree (committed, staged,
  unstaged and untracked files) with the merge base of `origin/main` (or an
  argument) and reports every problem. It runs from the top of the work tree
  whatever the current directory. It checks a change or deletion under
  `crates/*/src` with no journal change or no `CHANGELOG.md` change; a changed
  journal entry whose `docs/journal/README.md` row is missing or shows another
  status; and `cargo fmt --all -- --check` plus
  `cargo clippy --locked --workspace --all-targets -- -D warnings`, when Rust
  files changed or were deleted. A commit message line
  `Journal: not needed, because <reason>` or `Changelog: not needed, because
  <reason>` in a commit after the merge base waives the first two; the script
  prints the commit and the reason. With no merge base it exits 2 and says to
  pass a base or fetch `origin/main`.
- `scripts/test-pre-handoff`: a passing and a failing case per check in a
  temporary repository, and mutations that remove or weaken a check, each of
  which must make a named case fail. `.rack-ci.toml` runs it as
  `[checks.pre-handoff]`.
- `AGENTS.md`: the line-width rule and a "Pre-handoff check" section.
- `TPL_TAIL` in `crates/autobahn-client/src/dispatch.rs`: one sentence telling
  the worker to run `.autobahn/pre-handoff` if the repository has it. The
  template version changed (test `template_version_is_pinned`), and
  `prompt_tells_the_worker_to_run_pre_handoff` covers the sentence.

Only the worker runs the script. The supervisor does not: a worker can edit
the file, and the supervisor holds tokens the worker does not (AB-87).

## Decisions

- Waiver in a commit message, not a file or an environment variable: it is
  part of the branch the reviewer reads, and the script can print it. It
  counts only once committed.
- Clippy always runs the workspace default, the command in the task's
  acceptance criteria. An earlier version read the line from `.rack-ci.toml`;
  that line excludes `crates/researcher`, which has its own check, and a
  one-line `run = "cargo clippy ..."` was not matched.
- `PRE_HANDOFF_SKIP_CARGO=1` skips the cargo check; the 20-PR run below used it
  because the PRs were not built.
- `cargo fmt` without `--all` still formats every workspace member from the
  root; `--all` matters for a path dependency outside the workspace, which is
  how the test covers it.

## Ruled out: the line-width check

The check was written in commit 07927fb7 and run over the last 20 merged PRs
(the first-parent commits `b267e364` to `e92c30fc`), each with its first parent
as the base. That commit checks Markdown only. A
variant that also checked Rust `//` comments was run but never committed: it
reported 17 of 20 PRs. The branch is squash-merged and deleted, so the
Markdown rule is reproduced here. It reads added lines of changed `.md` files,
judged against the file at the base (a new file as it is now), and skips front
matter, fenced code, indented code after a blank line, tables, headings, link
definitions, HTML, lines with a URL, and lines with nowhere to break. A file
wraps if at most 5% of its wrappable lines are over 80 characters. `scan`
prints `<line> <length>` for each wrappable line. Run it with `LC_ALL=C`:
`chars` counts characters by dropping UTF-8 continuation bytes, and in a UTF-8
locale the count comes out too high.

````awk
awk '
  function chars(s) { gsub(/[\200-\277]/, "", s); return length(s) }
  { line = $0; sub(/\r$/, "", line) }
  {
    if (NR == 1 && line == "---") { front = 1; next }
    if (front) { if (line == "---") front = 0; next }
    t = line; sub(/^[ \t]+/, "", t)
    if (t ~ /^(```|~~~)/) { fence = !fence; blank = 0; next }
    if (fence) next
    if (t == "") { blank = 1; next }
    was_blank = blank; blank = 0
    if (was_blank && line ~ /^(    |\t)/) { code = 1 }
    else if (code && line ~ /^(    |\t)/) { next }
    else { code = 0 }
    if (code) next
    if (t ~ /^\|/ || t ~ /^#/ || t ~ /^</ || t ~ /^\[[^]]+\]:[ \t]/) next
    if (t ~ /:\/\//) next
    # A line that is only a code span or a link, after the list marker, has
    # nowhere to break.
    r = t
    sub(/^([-*+]|[0-9]+[.)])[ \t]+/, "", r)
    gsub(/`[^`]*`/, "X", r); gsub(/\[[^]]*\]\([^)]*\)/, "X", r)
    if (r !~ /[^ \t][ \t]+[^ \t]/) next
    print NR, chars(line)
  }'
````

and the file test:

```sh
scan | awk -v w=80 '{ t++; if ($2 > w) o++ } END { exit !(o * 20 <= t) }'
```

| Variant | PRs reporting | Lines reported |
| --- | --- | --- |
| Markdown and Rust comments, file wraps if at most 10% of its lines are over 80 (not committed) | 17 of 20 | 83 |
| Markdown only, 5%, lines that are one link or one code span exempt (07927fb7) | 10 of 20 | 19 |

The reports are real lines over 80 that reviews accepted: CHANGELOG entries
(`47987e74`, `4ce409ef`, `16c695db`), journal entries (`ae634243`,
`bf85ac89`, `2af71f53`, `aafb1ce3`) and a README (`9f399fcb`). They are not
false positives against the rule in `AGENTS.md`; they show the rule was not
applied to these PRs. Half of the accepted PRs would have failed, so the check
was removed from the script and its tests. The rule stays in `AGENTS.md`.

Reopen condition: the owner decides the rule is enforced from now on (a width
failure then means the PR is not accepted), or a rule narrower than 80 columns
for prose is written down. The rule above is the working check. Its tests were
only in 07927fb7.

## Verification

- `bash scripts/test-pre-handoff`: all cases and all mutations pass; a
  mutation whose pattern matches nothing stops the test.
- `.autobahn/pre-handoff` prints `ok` from the repository root and from
  `crates/researcher`.
- The script over the same 20 merge commits (base: first parent,
  `PRE_HANDOFF_SKIP_CARGO=1`), re-run on the final script: 18 print `ok`.
  `b321de2d` (a change inside a test in `crates/researcher/src/judge.rs`) and
  `93a41d9a` (test-hook deadlines in `crates/autobahn-client/src`) report no
  journal change and no CHANGELOG change. Both are the case the waiver line is
  for, so they are not false positives. The fmt and clippy check was not run
  over those PRs.
- `cargo fmt --all -- --check`, `cargo clippy --locked --workspace
  --all-targets -- -D warnings` and `cargo test --locked -p autobahn-client`.

## Left to do

- Whether the width check returns: see the reopen condition.
- After some weeks of use, count how often reviews still reject for journal,
  CHANGELOG, fmt or clippy.
