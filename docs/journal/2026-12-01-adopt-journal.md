---
status: shipped
opened: 2026-12-01
updated: 2026-12-01
task: AB-46
branch: task/ab-46
prs: [3]
---
# Adopt an engineering journal in docs/journal

Status: shipped with one part left to do (the worker prompt). `prs` is empty;
the dispatcher adds the pull request number when it opens the PR.

## Goal

Keep the reasoning and dead ends of non-trivial efforts in the tree, using the
convention of the `journal` skill in brayniac/custom-skills.

## What landed

- `docs/journal/README.md`: the convention for this repository. It keeps an
  index table, newest first, and no separate backlog file.
- `AGENTS.md` with an "Engineering journal" section; `CLAUDE.md` imports it
  with `@AGENTS.md`. Neither file existed before.
- Three retrospective entries, from the squash commits 937b1f5, 83eef78 and
  6e358ba and the bodies of the pull requests behind them (not public).

## Decisions

- The worker prompt is not changed here. `render_prompt` in
  `crates/autobahn-client/src/dispatch.rs` depends only on the task and its
  latest handoff, so attempts at the same task state share a prompt and can be
  compared (doc comment on `render_prompt`). Adding text only when the
  worktree has `docs/journal` makes the prompt depend on the repository, which
  changes that property and the sentinel renders behind
  `prompt_template_version` (test `template_version_is_pinned`). A
  claude-code worker reads `CLAUDE.md`, which imports `AGENTS.md`, so it gets the
  instruction. A pi worker run with `--no-context-files`
  (`crates/autobahn-client/src/config.rs:13`, `README.md:71`) reads neither
  file, so it does not.

## Left to do

Decide how a repository-dependent prompt part is versioned and recorded on the
attempt (`prompt_template`), then add a tail part naming `docs/journal` when
the worktree contains it. The prompt change is also needed for pi workers run with `--no-context-files`.
Reopen when a dispatched worker on this repository
finishes a non-trivial task without touching `docs/journal` despite `AGENTS.md`.

## Verification

`cargo test --workspace` passed on the branch head when this entry was closed;
docs-only change.
