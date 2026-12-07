---
status: shipped
opened: 2026-12-07
updated: 2026-12-07
task: AB-28
branch: task/ab-28
prs: []
---
# `complete` deletes a finished task's branches

## Goal

`dispatch` and `checkpoint` push to `task/<ref>`; nothing deleted it. The
server's `complete_task` has no git access, so a task merged from another
branch, or completed without a PR, left `task/<ref>` on the remote and, after a
failed job, `task/<ref>-<job id>` branches locally (AB-28, "Problem").

## What shipped

- `crates/autobahn-client/src/complete.rs`: the cleanup.
- `Client::complete` in `lib.rs` and the `complete` MCP tool in `mcp.rs`.
- `crates/autobahn-client/tests/complete.rs`: fast-forward merge, squash merge
  with a later commit on main, unmerged branch, and a job branch with an
  uncommitted worktree.
- `docs/design.md`, "Local client", `complete`; the autobahn, delegate and
  lead-resume skills call `complete` for git tasks and open the PR from
  `task/<ref>`.

## Decisions

- Squash merges are detected with `git merge-tree --write-tree` from the merge
  base: the branch is merged when merging it into the default branch gives the
  default branch's own tree. It needs git 2.38 or later. Disabling that call
  makes the squash test fail (checked by editing the subcommand name).
- `gh` is a fallback for a merged PR head, tried only for a remote that is not
  a local path, so tests never run it.
- The cleanup runs only for `state` `done`, and a failure in it is a warning:
  the task is already complete on the server.
- Local branches are deleted when contained in the remote task branch (before
  its deletion) or in the default branch, so a kept unmerged remote branch
  does not keep its local copy.

## Ruled out

- Reverse-applying the branch's diff to the default branch's tree: needs the
  patch on stdin and `Repo::git` trims its output, which would drop the final
  newline. Reopen if `merge-tree` proves too strict.

## Left to do

- A task whose project was renamed after its branch was made keeps the branch
  under the old key; `complete` looks only at the current ref.
- A running job's worktree for the same task is not detected; a clean one
  would be removed.
