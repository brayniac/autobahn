---
status: shipped
opened: 2026-12-01
updated: 2026-12-01
task: AB-46
branch: task/ab-46
prs: []
---
# Adopt an engineering journal in docs/journal

Status: shipped with one part deferred (the worker prompt). The PR number is
not known when this is written; fill `prs` when the PR is opened.

## Goal

Keep the reasoning and dead ends of non-trivial efforts in the tree, using the
convention of the `journal` skill in brayniac/custom-skills.

## What landed

- `docs/journal/README.md`: the convention for this repository. It keeps an
  index table, newest first, and no separate backlog file.
- `AGENTS.md` with an "Engineering journal" section; `CLAUDE.md` imports it
  with `@AGENTS.md`. Neither file existed before.
- Three retrospective entries, from the bodies of PR #31, #33 and #34.

## Decisions

- The worker prompt is not changed here. `render_prompt` in
  `crates/autobahn-client/src/dispatch.rs` depends only on the task and its
  latest handoff, so attempts at the same task state share a prompt and can be
  compared (doc comment on `render_prompt`). Adding text only when the
  worktree has `docs/journal` makes the prompt depend on the repository, which
  changes that property and the sentinel renders behind
  `prompt_template_version` (test `template_version_is_pinned`). The worker
  already reads the repository's `AGENTS.md`/`CLAUDE.md`, which now carries the
  instruction, so the gap is small.

## Deferred

Decide how a repository-dependent prompt part is versioned and recorded on the
attempt (`prompt_template`), then add a tail part naming `docs/journal` when
the worktree contains it. Reopen when a dispatched worker on this repository
finishes a non-trivial task without touching `docs/journal` despite `AGENTS.md`.
