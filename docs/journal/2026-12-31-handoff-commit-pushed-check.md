---
status: shipped
opened: 2026-12-31
updated: 2027-01-01
task: AB-4705
branch: task/ab-4705
prs: []
---
# Dispatch checks that the handoff's commit was pushed to its repository

## Goal

`choose_base` in `crates/autobahn-client/src/dispatch.rs` fetched from the
remote of the handoff's repository but did not check that the handoff's
commit was on it. A handoff naming the project's repository and a commit
pushed only to another repository dispatched, and the job would then push
the other repository's history to the project's, which breaks the rule that
work is pushed only to a repository someone named (AB-192). Found by the
review of AB-188 ([handoff from another
repository](2026-12-30-handoff-from-another-repository.md)), whose fix tells
people to record a corrected handoff by hand.

## Findings

- `git fetch <remote> <sha>` cannot show the remote has the commit. Tried
  with git 2.47.3 against a local bare repository: a fetch of a commit that
  exists only in the local repository succeeds, because git skips the
  request for an object it already has. The commit is always local in the
  case at hand.
- Before this change, a handoff whose `code.branch` was deleted on the
  remote failed dispatch at the fetch: `git fetch <remote>
  +refs/heads/<b>:...` exits 128 with `couldn't find remote ref`. So the
  first legitimate case below did not work at all.
- The legitimate cases and what this checkout can see of each:
  - Branch deleted on the remote after a squash merge, from another
    checkout: the remote-tracking ref stays here (a fetch without prune
    keeps it). It shows that this checkout once fetched the commit from
    `origin`, not that the project's repository had it (see below).
  - The same, deleted from this checkout (as `complete` does with
    `git push --delete`): git deletes the remote-tracking ref and its
    reflog with it, so nothing here shows where the commit was.
  - Force-pushed branch fetched here before: the reflog of the
    remote-tracking ref keeps the old commit. Not fetched here before:
    nothing shows it.
  - A sandboxed job: `choose_base` runs before the sandbox exists, in the
    dispatcher's checkout, so nothing differs.
  - A `no_push` job pushes nothing, so the rule is not at stake. It is
    still fetched and checked (`find_remote`, `dispatch.rs`, refuses a
    repository that is not a clone of the handoff's, for `no_push` too),
    but the result is not used.
- A remote-tracking ref or a reflog entry can come from another
  repository (review of PR #364): `origin` pointed at another repository,
  an orphan commit pushed there and fetched, `origin` set back. The
  round-1 check took the stale `refs/remotes/origin/x` as proof, and the
  foreign history reached the project's remote. The same with the reflog,
  once the project has an `x`.
- The whole-remote fetch used the repository's refspecs: a custom
  `+refs/heads/*:refs/heads/*` overwrote a local branch, and a
  single-branch clone never fetched the branch with the commit. With a
  stale `refs/remotes/origin/t` and a new branch `t/sub`, a `--no-prune`
  fetch fails with `cannot lock ref`.
- In a shallow clone the history that meets the remote's branches can be
  cut off, so a commit shares no history with them as far as the clone
  knows.

## Decisions

- `Repo::pushed_to` (`crates/autobahn-client/src/git.rs`) fetches the
  handoff's branch (a failure is no error) and counts the commit as pushed
  if that branch has it. Else it fetches every branch with the refspec
  `+refs/heads/*:refs/remotes/<remote>/*`, `--no-prune`, whatever the
  repository's config says, and lists the live branches with
  `git ls-remote --heads`. Only a remote-tracking ref of a live branch
  counts as proof. A failed fetch is an error with git's message; a ref in
  the way of a new branch (`cannot lock ref` with `cannot create`) gets
  the fix `git remote prune <remote>`, rather than pruning the user's refs
  without asking.
- Live refs are matched by name, not also by commit (round 3). The forced
  fetch has just set each live ref, and comparing commits dropped a branch
  that moved between the fetch and the list, which could refuse a commit
  that is on it. What remains: a stale ref whose branch is made again on
  the remote in that moment counts as live at its old commit. Reopen if:
  that case is seen.
- A fetch that fails because another process moved a ref (`is at X but
  expected Y`) is run once more, then reported with git's message (round
  3). Once, because a second failure means fetches that keep overlapping,
  and the caller can dispatch again.
- A stale remote-tracking ref or a reflog entry is not proof (review of PR
  #364). It is used only to name, in the warning, where the checkout saw
  the commit, and only once the commit shares history with a live branch;
  otherwise the result is `Unrelated`. So a squash-merged-and-deleted
  branch and a force-pushed one now get the warning too, where round 1 was
  silent: the reviewer preferred a warning, and a `set-url` to a fork
  leaves the same refs. Reopen if: the warning proves noisy for squash
  merges and a source is found that ties a ref to the remote's URL.
- Refuse only what no legitimate case produces: a commit not in the
  checkout after the fetch, or one whose history shares no commit with any
  live branch, when the remote has branches and the checkout is not
  shallow. The error names the handoff, the commit and the repository, and
  says to push the commit to a branch of the repository or to record a
  corrected handoff (`handoff_fix`).
- Warn, not refuse, for a commit whose history meets a live branch, one in
  a shallow clone, or one on a remote with no branches. A branch
  squash-merged and deleted, or force-pushed, leaves the same state as a
  commit pushed only to a fork of the repository, and the task asks for a
  warning when a legitimate case cannot be told apart. The warning names
  the handoff, the commit, the repository, how many of its commits are on
  no live branch, and a stale ref or reflog entry that has it; its fix
  starts with `cancel_job` (the job's id, or the group's), as AB-188's
  does. Reopen if: a source is found that tells a deleted or force-pushed
  branch from a fork here, such as a record of what earlier jobs pushed.
- `choose_base` returns the refusal (`Base::unpushed_refusal`) and the
  warning (`Base::unpushed`) instead of deciding. `prepare` ignores both for
  a `no_push` job. `dispatch_group` (`groups.rs`) uses them only when the
  group's base is the handoff's commit: a group with `base` another commit
  and `handoff: "none"` pushes none of the handoff's history. With no
  `base`, it refuses before it resolves the handoff's commit, which may not
  be in the checkout; with one, a commit that is not there is just not the
  base (round 3).
- The group's warning is kept in `GroupFile::unpushed` (optional, so older
  files load), and `group_view` and `group_base` show it, so it is not only
  in the first dispatch's result.

## Ruled out

- Fetching by commit id as evidence: see Findings. Reopen if: a cheap way
  to ask the remote without the local object is found (a fetch into an
  empty repository costs a clone's worth of traffic).
- Matching a squash merge by patch id of the branch's combined diff against
  the default branch's commits. Not tried: it misses a squash with a
  conflict resolution or a handoff commit older than the merged head, and
  would turn those legitimate cases into refusals.

## Review findings

The review of PR #364 (round 1, at fb97bb61) rejected it for:

- A stale remote-tracking ref or a reflog entry was taken as proof, so a
  commit fetched while `origin` pointed at another repository was
  accepted (see Findings).
- A group with its own `base` and `handoff: "none"` was refused, or
  warned, for the handoff's commit, which it does not use.
- A group's warning was only in the first dispatch's result.
- Tests missing for several branches of `pushed_to`, which mutations
  survived.
- The comment in `choose_base` and this entry said a `no_push` job was not
  checked, and that its repository need not be a clone.
- A shallow clone could be refused as `Unrelated`.
- The whole-remote fetch depended on the repository's refspecs.

The review of round 2 (at d1302f4a) asked for these fixes, made in round 3:

- A group whose handoff commit is not in the checkout got git's `rev-parse`
  error, also with its own `base` and `handoff: "none"`, because
  `dispatch_group` resolved the commit before it looked at the refusal.
- A branch that moved between the fetch and `git ls-remote` was not
  counted as live, so a commit on `main` was refused when the remote's
  other branch shared no history with it.
- The row in the journal's index said that remote-tracking refs and
  their reflog count as pushed.
- The advice to prune was given for every `cannot lock ref`, also when
  another fetch had moved the ref (`is at X but expected Y`). In the
  reviewer's three rounds of six concurrent fetches over 200 branches, 17
  of 18 failed that way.
- Dropping the `no_push` guard of the warning survived the tests.
- Findings said that a kept remote-tracking ref shows that the commit was
  pushed.

## What shipped

Round 1: commit 73c7b55 on `task/ab-4705` (`Repo::pushed_to` and
`HandoffCommit`, the check in `choose_base` and `prepare`, the group's
warning, the rule in `docs/design.md`) and 6c30f9d (the group test).

Round 2: e09b5d8d and a83c556c: `pushed_to` and `seen_on` in
`crates/autobahn-client/src/git.rs`, `Base::unpushed_refusal` in
`dispatch.rs`, the group's `base` check and `GroupFile::unpushed` in
`groups.rs`, and the rule in `docs/design.md`.

Round 3: the group's refusal in `groups.rs`, and `pushed_to`,
`fetch_every_branch` and `ref_conflict` in `git.rs`, with the unit test
`a_failed_fetch_says_which_ref_conflict_it_met`.

Tests in `crates/autobahn-client/tests/dispatch.rs`:

- `a_handoff_commit_pushed_only_to_another_repository_is_refused`: an
  orphan commit pushed only to another bare repository, then a commit in no
  repository; both refused naming the handoff, the commit and the
  repository, the worker does not run, nothing is pushed, the task is
  `ready`; the correction then dispatches.
- `a_stale_ref_from_another_repository_is_not_proof`: the `set-url` case,
  refused with the stale `refs/remotes/origin/x`, and again when only the
  reflog of that ref has the commit.
- `a_handoff_commit_on_no_branch_of_its_repository_gets_a_warning`: a local
  commit on top of main; the job runs, with one warning naming all three
  and `cancel_job` with the job's id.
- `a_handoff_commit_not_on_its_live_branch_gets_a_warning`: `code.branch`
  names a live branch that does not have the commit.
- `a_handoff_commit_on_another_branch_dispatches_whatever_the_refspec`: a
  commit pushed from another clone to a branch the handoff does not name,
  with the default refspec, `+refs/heads/*:refs/heads/*` (the local branch
  of that name is left alone) and a single-branch refspec; no warning.
- `a_handoff_commit_on_a_remote_with_no_branches_gets_a_warning`.
- `a_failed_fetch_of_the_handoffs_repository_is_an_error`: a remote moved
  away gives git's message and the task is `ready` with no lease; a stale
  `t` in the way of `t/sub` names `git remote prune origin`, and after it
  the dispatch works.
- `a_handoff_commit_in_a_shallow_clone_gets_a_warning`: a commit on a
  branch deleted since a `--depth=1` clone, whose known history meets no
  live branch.
- `a_handoff_on_a_branch_deleted_after_a_squash_merge_dispatches`: the
  warning naming the stale ref while it is here, and without it once the
  branch is deleted from this checkout.
- `a_handoff_on_a_force_pushed_branch_dispatches`: the warning naming the
  reflog, whose entry is a descendant of the handoff's commit.
- `a_no_push_job_is_not_refused_for_an_unpushed_handoff_commit`.
- `a_no_push_job_gets_no_warning_for_an_unpushed_handoff_commit`: a local
  commit on top of main.
- `a_handoff_commit_on_a_branch_that_moves_during_the_check_dispatches`: an
  upload-pack wrapper moves `main` before each request, and the remote has
  an orphan second branch; no warning.
- `a_failed_fetch_of_a_ref_moved_by_another_fetch_runs_once_more`: an
  upload-pack wrapper that fails with git's message; one failure
  dispatches, two are an error with no advice to prune.
- `a_sandboxed_job_gets_the_handoff_commit_check`.

In `crates/autobahn-client/tests/supervisor/groups.rs`:

- `groups::a_group_from_an_unpushed_handoff_commit`: the refusal with no
  group file and no job; the warning once, with `cancel_job` and the
  group's id, and again from `group_view` and on the first job after a
  new dispatcher reads the group file.
- `groups::a_group_with_its_own_base_is_not_checked_against_the_handoff`:
  an unrelated and a local-only handoff commit, each with `base` main's
  head and `handoff: "none"`; the group is made with no warning.
- `groups::a_group_whose_handoff_commit_is_missing`: refused with the
  handoff, the commit and the repository; with `base` main's head, told to
  pass `handoff: "none"`, and made with no warning once it does.

Mutations in round 2, each made alone by a script that patched the source,
ran the tests above and restored it; the test named fails under each
(others also failed under some; `a_sandboxed_job_gets_the_handoff_commit_check`
failed under several for load, as it does unmutated at times):

- The check undone (`match HandoffCommit::Yes`): 9 of 17 dispatch tests
  fail, among them the refusal, warning, stale-ref, shallow, no-branch,
  live-branch, squash and force-push tests.
- The remote's having branches ignored:
  `a_handoff_commit_on_a_remote_with_no_branches_gets_a_warning`.
- A successful branch fetch taken as pushed without looking for the commit:
  `a_handoff_commit_not_on_its_live_branch_gets_a_warning` (and the
  force-push and stale-ref tests).
- A failed whole-remote fetch ignored:
  `a_failed_fetch_of_the_handoffs_repository_is_an_error`.
- The whole-remote fetch skipped:
  `a_handoff_commit_on_another_branch_dispatches_whatever_the_refspec`.
- The reflog ancestry reversed: `a_handoff_on_a_force_pushed_branch_dispatches`.
- A stale ref taken as proof (the live filter dropped):
  `a_stale_ref_from_another_repository_is_not_proof`.
- A reflog entry taken as proof before the `Unrelated` check:
  `a_stale_ref_from_another_repository_is_not_proof`.
- Shallow ignored: `a_handoff_commit_in_a_shallow_clone_gets_a_warning`.
- `--refmap=` dropped:
  `a_handoff_commit_on_another_branch_dispatches_whatever_the_refspec`.
- A group always checked against the handoff:
  `groups::a_group_with_its_own_base_is_not_checked_against_the_handoff`.
- `group_view` not showing the stored warning, and `group_base` not
  adding it to a job: `groups::a_group_from_an_unpushed_handoff_commit`.

Mutations in round 3, each fix undone alone behind an environment switch in
one build, which passed the same tests with no fix undone:

- The group's refusal before the commit is resolved, and the missing commit
  accepted with a `base`, each:
  `groups::a_group_whose_handoff_commit_is_missing`, on git's `rev-parse`
  error.
- Live refs matched by commit as well:
  `a_handoff_commit_on_a_branch_that_moves_during_the_check_dispatches`, on
  "shares no history".
- The advice to prune for every `cannot lock ref`:
  `a_failed_fetch_says_which_ref_conflict_it_met` and
  `a_failed_fetch_of_a_ref_moved_by_another_fetch_runs_once_more`.
- No second fetch:
  `a_failed_fetch_of_a_ref_moved_by_another_fetch_runs_once_more`.
- The `no_push` guard of the warning dropped:
  `a_no_push_job_gets_no_warning_for_an_unpushed_handoff_commit`.

Round 1's mutations, at 73c7b55, as recorded then:

- The check undone (every result accepted): the refusal, warning, squash,
  sandbox and group tests fail.
- The `no_push` arm dropped: the `no_push` test fails.
- `--prune` for `--no-prune`: the squash and sandbox tests fail. (In round
  2 a stale ref only changes the warning's wording.)
- The reflog lookup skipped: the force-push test fails.
- The branch fetch's error propagated, as before: the squash and sandbox
  tests fail.
- The group's warning dropped (`groups.rs`): the group test fails.

## Verification

Round 2, on Linux, at b0bdab0c, on an 8-core machine with a load average
above 150 from other jobs. The worker reached its time limit before it had
rerun every failure, so the lead took these figures from its logs:

- `cargo test --locked -p autobahn-client --no-fail-fast`: every target
  passed (`--lib`: 701 passed, 1 ignored) except two. `dispatch` had 219
  passed and 10 failed; `supervisor` had 317 passed, 12 failed and 1
  ignored. All the tests of this change passed, the sandboxed one included.
- The 22 failures are in tests that this change does not touch. Five of the
  `dispatch` ones were rerun alone: four passed, and
  `a_claude_worker_alive_after_its_result_is_stopped_and_succeeds` failed
  again, on a time limit. The other 17 were not rerun here.

Round 3, on the same machine under the same load, the affected tests only;
the full suite is left to rack-ci:

- `cargo test --locked -p autobahn-client --test dispatch -- handoff_commit
  handoff_on_a no_push_job stale_ref_from failed_fetch_of`: 20 passed.
- `--test supervisor -- groups::a_group`: 6 passed. `--lib --
  git::tests::a_failed_fetch`: 1 passed.
- `cargo fmt --all -- --check` and `cargo clippy --locked -p
  autobahn-client --all-targets -- -D warnings`: clean.

## Left to do

- `Repo::fetch_containing` (`git.rs`), which checks a group's `base`,
  still takes a stale remote-tracking ref as proof. Not changed here: the
  task is the handoff's commit. File a task if a group's `base` can name a
  commit from another repository.
