---
status: shipped
opened: 2026-12-08
updated: 2026-12-08
task: AB-153
branch: task/ab-153
prs: []
---
# Keep .autobahn-handoff.md out of a worker's commits and pushes

## Goal

A headless worker writes its handoff to `.autobahn-handoff.md` at the top of
its worktree. On 2026-12-08, in another project's public repository, a worker
committed that file (added in one commit, changed in a later one) and the
supervisor pushed the task branch with it in its history. The file's name and
its contents (task notes) were not allowed in that repository's history.
Rebuilding the branch without the file took a `git rm` partway through a
`cherry-pick`, and the old branch stayed on the remote until the owner had it
deleted. In a later job in the same repository the worker left the file
untracked, so it does not happen on every job.

The goal is that the file cannot reach a commit the supervisor pushes.

## Why the existing check did not stop it

The check came from AB-20 (5ef5f0e, subject `(#18)`), and AB-23's task body
refers to it. Before this change it was in `dispatch::finish` and
`supervisor::push_side_branch`: after the client's own commit
(`Repo::commit_all` with `HANDOFF_FILE` in `exclude`), it ran
`git cat-file -e <tip>:.autobahn-handoff.md` and refused to push if the path
existed. It looked at the tip only. `commit_all` removes an excluded path
from the index (`git rm --cached`), so when the worker had committed the file,
the client's commit deleted it, the tip had no file, the check passed, and the
push carried the worker's commits that had it. The check caught only a hook
that staged the file into the client's own commit
(`a_commit_with_the_handoff_path_is_not_pushed`). The old test
`a_committed_handoff_file_is_read_and_removed` asserted only that the tip's
tree lacked the file, so it passed with the file in the branch's history.

## Decision

Build options 1 and 2 of the task together, and keep the file's path.

1. When the supervisor creates the worktree (`supervisor::prepare`, after
   `add_job_worktree`, before `Snapshot::take`), it calls
   `shared_state::exclude_handoff_file`, which appends `/.autobahn-handoff.md`
   to `<common git dir>/info/exclude` unless the line is there. Git has no
   per-worktree exclude file (`info/` is in the common directory), so the line
   applies to every worktree of the repository, including the main one, and
   stays after the job. That is harmless for a file only dispatch writes, and
   it also keeps the file out of a lead's `git add -A` in the main checkout.
   The owner accepted the permanent line on 2026-12-08. An
   `info/exclude` that is not a regular file (symlink, FIFO) or over 1 MiB is
   not written, and the job gets a warning; check 2 still applies.
2. Before any push, `dispatch::refuse_handoff_in_history` lists the commits in
   `base_commit..tip` that touch the path
   (`git rev-list --full-history tip ^base -- :(top,literal).autobahn-handoff.md`)
   and keeps those whose tree has it, which leaves out the client's own
   deleting commit. If any remain, nothing is pushed and the job fails with an
   error naming those commits ("... commits A, B add or change it ...; not
   pushing"). It runs in `finish` and in `push_side_branch`. `--full-history`
   keeps a side branch that added and removed the file, which default history
   simplification prunes at the merge. Commits reachable from the push
   remote's tracking refs are left out (`--not --remotes=<remote>`, added in
   round 2): a worker that rebased onto `origin/main` brings main's commits
   into `base..tip`, and if main holds an earlier leak, every later rebased
   job would fail with an error the lead cannot act on. A stale tracking ref
   leaves out fewer commits, so the check errs towards refusing. On the stop
   path a refusal is a job warning ("side branch push refused: ..."), because
   the job's error there is already "stopped by ...".

Failing the job was chosen over rewriting the worker's commits without the
file. A rewrite changes every sha after the first offending commit, and the
handoff names commits by sha; the worktree is kept, so the lead can rebuild
the branch knowing which commits to fix.

A side effect had to be fixed: once the path is ignored, `git add --all -- :/
':(top,literal,exclude).autobahn-handoff.md'` exits 1 ("The following paths
are ignored ...") when an untracked file or directory is at that path, which
happens when the client cannot remove a directory the worker left there
(`an_unremovable_handoff_directory_is_not_pushed` went red). `commit_all` now
leaves out the exclude pathspec of a path that `git check-ignore` reports
ignored; `--all` does not add an ignored path, and the `git rm --cached` that
follows still removes a tracked one.

The prompt now says: "Do not commit it, and do not add it with `git add -f`:
a branch whose history has it is not pushed. It is read and removed when you
exit." Round 1's wording claimed git ignores the file through
`info/exclude`, which is false when `exclude_handoff_file` fails. That
changes `TPL_TAIL`, so both `autobahn-dispatch` (pinned
`c4aeac7c...` in `template_version_is_pinned`; round 1 had `684f6184...`,
before AB-153 `3d7f983b...`) and
`autobahn-experiment` template versions change; the CHANGELOG says so.

## Ruled out

- Option 3, moving the handoff file into the job's state directory. A Codex
  worker runs with `codex exec -s workspace-write` (the command in
  docs/agents.md, "Codex headless"; a worker's command is set in
  `client.toml`, `crates/autobahn-client/src/config.rs`). Codex's own
  documentation gives that sandbox's writable roots as the working directory
  and the temp directory; this was not checked in this repository. If it
  holds, the worker could not write a file in
  `~/.local/state/autobahn/jobs/<id>/`. The maintainer-sweep
  triage worker refuses `--add-dir` (`maintain/mod.rs`), the flag that would
  widen it. Reopen if every configured worker can write outside its worktree,
  or if the job directory moves inside the sandbox's writable roots.
- `core.excludesFile` set through the job's `hooks.gitconfig` (included by the
  environment for the worker's git only, so nothing persists in the
  repository). It replaces the user's global excludes file rather than adding
  to it, so files the user ignores globally (`.DS_Store`, editor files) would
  become untracked in the worktree and `commit_all` would commit them. Copying
  the global file's contents into the job's file was possible but adds a
  snapshot of user config that can go stale. Reopen if writing to the
  repository's `info/exclude` turns out to be unwelcome.
- Rewriting the offending commits without the file on the job's branch. See
  Decision; reopen if leads find the failed job's repair step too costly.

## What shipped

- `crates/autobahn-client/src/shared_state.rs`: `exclude_handoff_file`.
- `crates/autobahn-client/src/supervisor.rs`: the call in `prepare`, the
  history check in `push_side_branch`, the stop path's warning.
- `crates/autobahn-client/src/dispatch.rs`: `commits_with_handoff`,
  `refuse_handoff_in_history`, the check in `finish`, the prompt line.
- `crates/autobahn-client/src/git.rs`: `commit_all` skips the exclude
  pathspec of an ignored path.
- README, `docs/design.md` (dispatch section), CHANGELOG under Unreleased.

## Verification

- `a_committed_handoff_file_is_read_and_removed` (worker runs `git add -A &&
  git commit` with the file present): succeeds, the handoff is recorded, and
  `git log --full-history refs/heads/task/web-1 -- .autobahn-handoff.md` on
  the remote is empty. Mutation: with `exclude_handoff_file` returning early,
  the job fails with "... commit <sha> adds or changes it ...; not
  pushing".
- `a_force_added_handoff_file_is_not_pushed` (worker `git add -f`s the file,
  commits, makes an unrelated commit, changes the file and commits): the job
  fails, the error names both commits that have the file and not the
  unrelated one, no `task/web-1*` branch is on the remote, and the worker's
  handoff is recorded. Mutation: filtering the found commits to the tip only
  (the old check) makes the job push and the test fail.
- `shared_state` unit tests: the line is added once after a final line with
  no newline and git ignores the file in a linked worktree; a symlinked
  `info/exclude` is not written through.
- Round 2 mutations, each run against the handoff tests in
  `tests/dispatch.rs` and `tests/supervisor.rs` on 2026-12-08: removing
  `--full-history` fails
  `a_handoff_file_on_a_merged_side_branch_is_not_pushed`; removing the
  `cat-file -e` filter fails `a_force_added_handoff_file_is_not_pushed`;
  removing the check from `push_side_branch` fails
  `the_stop_path_does_not_push_a_committed_handoff_file`; dropping
  `--not --remotes=<remote>` fails
  `a_leak_already_on_the_remote_does_not_refuse_a_rebased_job`.
- `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets
  --locked -- -D warnings`, `cargo test --workspace --all-targets --locked`:
  all passed on macOS on 2026-12-08 after round 2 (one run; the
  autobahn-client lib has 216 tests, the dispatch integration tests 133).

## Review of round 1 (9221ca3)

A fresh review rejected round 1 with these findings; round 2 answers each.

- A false positive after a rebase onto a main holding an earlier leak
  (reproduced by the reviewer in a scratch repository). Fixed by leaving out
  commits on the remote; test
  `a_leak_already_on_the_remote_does_not_refuse_a_rebased_job`.
- The stop path only logged a refused side-branch push. It is now a job
  warning; test `the_stop_path_does_not_push_a_committed_handoff_file`.
- The prompt claimed git always ignores the file. Reworded, see Decision.
- Mutations that survived: removing `--full-history` (now caught by
  `a_handoff_file_on_a_merged_side_branch_is_not_pushed`), removing the
  `cat-file -e` tree filter (now caught by
  `a_force_added_handoff_file_is_not_pushed`, which asserts the client's own
  deleting commit is not named), and removing the check from
  `push_side_branch` (now caught by the stop-path test).
- The comment on `a_committed_handoff_directory_is_removed_from_the_pushed_tip`
  said the worker commits the directory; with the exclude line it does not.
  Comment fixed.
- `docs/design.md`: rationale sentence removed, the duplicate-line case
  described.
- This entry cited docs/agents.md for Codex's writable roots, which it does
  not state. Corrected in Ruled out.

## Left to do

Nothing for AB-153. A job running while another job adds the line reports
`info/exclude: changed` in its warnings, once per repository; this is
documented in `docs/design.md` and left as is.
