# Agent instructions

## Engineering journal

This repository keeps an engineering journal in `docs/journal/`. Read
`docs/journal/README.md` for the format before writing an entry.

- For a non-trivial change (a feature, an investigation, a refactor or a
  migration), open or update the entry for it in the same change (commit or
  branch) as the work. Skip it for a typo, a lint fix, a version bump or a
  single-file mechanical change.
- Search `docs/journal/` first, including `status: no-go` entries, so a
  recorded dead end is not tried again without new evidence.
- Record decisions and ruled-out options with their reason and a reopen
  condition. Cite a PR, commit or file for every claim. Do not invent any.
- When the work is complete, set the entry's state (shipped, no-go or
  superseded), update `updated`, and update its row in
  `docs/journal/README.md` in the same change. Leave `prs` for whoever opens
  the pull request.
- This repository is public. An entry must not name a client, an employer or an
  engagement.

## Line width

Markdown prose wraps at 80 characters: `AGENTS.md`, `CHANGELOG.md`, the
journal entries and the `docs/` files that already wrap. Rust comments (`//`,
`///`, `//!`) wrap at 80 as well; `rustfmt` does not wrap them, so wrap them by
hand. Code follows `rustfmt`.

These lines may run past 80: table rows, headings, fenced code, link
definitions, a line with a URL, and a list item that is one link or one code
span. A file that does not wrap now stays as it is, and an added line follows
the file around it; `docs/memory.md` is an example. Look at the file before
adding to it.

## Pre-handoff check

Before the final commit, run `.autobahn/pre-handoff` and fix what it reports.
It compares your branch with its merge base with `origin/main` (or a base given
as an argument) and reports every problem it finds. It does not fetch, so if
you merged main into the branch, fetch `origin/main` first; otherwise main's own
changes count as yours. It reports:

- a change under `crates/*/src` with no change under `docs/journal/`, or with
  no `CHANGELOG.md` change;
- a changed journal entry whose row in `docs/journal/README.md` is missing or
  shows a different status;
- `cargo fmt --all -- --check` and
  `cargo clippy --locked --workspace --all-targets -- -D warnings`, when Rust
  files changed or were deleted.

It does not check line width. A width check reported accepted lines over 80 in
10 of the last 20 merged PRs, so it was left out; see
`docs/journal/2026-12-17-pre-handoff-script.md`. Keep to the rule above.

A test-only or mechanical change under `crates/*/src` can skip the journal or
the CHANGELOG. Say so in a commit message of the branch with a line
`Journal: not needed, because <reason>` or
`Changelog: not needed, because <reason>`. The script prints the reason, and
the reviewer reads it. A line with no reason does not count. A waiver counts
only once it is committed, so commit it and then run the script again. A
waiver is for a branch that has no such change at all; do not add one to a
later commit of a branch that has the entry.

Only the worker runs the script; the supervisor does not, because a worker can
edit it. `scripts/test-pre-handoff` tests it and runs in rack-ci.
