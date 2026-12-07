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
failed job, `task/<ref>-<job id>` branches locally (AB-28 task body).

## What shipped

- `crates/autobahn-client/src/complete.rs`: the cleanup.
- `Client::complete` in `lib.rs` and the `complete` MCP tool in `mcp.rs`.
- `crates/autobahn-client/tests/complete.rs`: fast-forward merge, squash merge
  with a later commit on main, unmerged branch, a job branch with an
  uncommitted worktree, a local branch with an unpushed commit, and a clean
  job worktree on `task/<ref>`.
- `docs/design.md`, "Local client", `complete`; the autobahn, delegate and
  lead-resume skills call `complete` for git tasks and open the PR from
  `task/<ref>`.

## Decisions

- Squash merges are detected with `git merge-tree --write-tree` from the merge
  base: the branch is merged when merging it into the default branch gives the
  default branch's own tree. It needs git 2.40 or later (`merge-tree --merge-base`; `--write-tree` is 2.38); on older git the check fails and the branch is kept. Disabling that call
  makes the squash test fail (checked by editing the subcommand name).
- `gh` is a fallback for a merged PR head, tried only for a GitHub remote and
  limited with `--repo` and `--base <default branch>`, so tests never run it
  and a PR merged into another branch does not count.
- The remote branch is deleted with `--force-with-lease=<ref>:<tip>`, so a push
  made after the ls-remote survives.
- Job worktrees on `task/<ref>` itself are removed too: dispatch uses that name
  for the job branch unless it is taken.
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
- `complete_task` refuses a task leased by another holder and `claim_task`
  refuses a done task, so a running job cannot be working on it. The
  remaining window is a supervisor that has released the task and is still
  uploading its attempt: `supervisors/<id>/lock` is not read, so that job's
  clean worktree can be removed.
- Ignored files in a job worktree are not checked and are removed with it.
