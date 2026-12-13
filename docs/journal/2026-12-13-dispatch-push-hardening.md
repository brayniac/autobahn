---
status: shipped
opened: 2026-12-13
updated: 2026-12-13
task: AB-39
branch: task/ab-39
prs: []
commits: [f4036e9, 7dc35e7, b3e04a6]
---
# Dispatch compares push URLs and resolves job records from an open directory

Status: shipped.

## Goal

Close three gaps the final review of AB-35 (#34) left: a push URL set during a
job redirected the push; the job record directory was checked and then used by
path; and with `extensions.worktreeConfig` the URL read at spawn could differ
from the one read before the push.

## What landed

- `Repo::push_urls` (`crates/autobahn-client/src/git.rs`) reads
  `git remote get-url --push --all`; `PushTarget.push_urls` records it at spawn.
- `check_remote_unchanged` (`crates/autobahn-client/src/dispatch.rs`) compares
  the fetch URL and the push URLs before `finish` pushes and before the stop
  path's side-branch push (`crates/autobahn-client/src/supervisor.rs`).
- `DirFd` (`crates/autobahn-client/src/shared_state.rs`): records are opened,
  renamed, listed and removed relative to one directory opened with
  `O_NOFOLLOW`.
- `supervisor::prepare` reads the push target in the job's worktree.

## Decisions

- `code.repo` stays the fetch URL. `Repo::remote_for` finds a pickup's remote by
  fetch URL, and `push_with` succeeds only if the pushed commit reads back
  through that URL. A differing push URL goes in the job's warnings.
- Every push URL is compared. `get-url --push` without `--all` prints only the
  first, and `git push` sends to all of them.

## Ruled out

- Recording the push URL in `code.repo`: a pickup could not match it to a
  remote. Reopen if `remote_for` matches push URLs and the post-push check reads
  the push URL.

## Review findings

Defects in the unreviewed pi-local attempt (f4036e9, 7dc35e7), fixed in
b3e04a6:

- Only the first push URL was compared.
- The stop path pushed without any URL check.
- Records were opened without `O_NONBLOCK`, so a FIFO at a record name blocked
  the reader.
- The common git directory was opened with `O_NOFOLLOW`. `common_dir` prints
  the resolved path, so no repository reached that refusal; it was dropped
  anyway.
- The `worktreeConfig` test also passes on main: `git worktree add` copies
  `config.worktree` (git 2.54.0).

## Verification

On macOS with git 2.54.0, `GIT_CONFIG_*` unset, main at 5fdff8a merged:
`cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets --
-D warnings` pass, and `cargo test --workspace` reports 931 passed, 0 failed.

With main's source and the new tests, all of them fail (the FIFO one hangs
until killed). The record tests were run there with the `after_open` hook added
after main's `is_dir` check.

## Left open

- `core.sshCommand` and `remote.<r>.receivepack` can redirect a push without
  changing a URL; a change is reported as "config: changed" only.
- A push URL a worker left in the repository config is what the next job reads
  at spawn. Addressed by AB-191
  ([2026-12-13-push-config-at-spawn.md](2026-12-13-push-config-at-spawn.md)),
  which also compares `core.sshCommand` and `receivepack`.
