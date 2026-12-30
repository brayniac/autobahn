---
status: shipped
opened: 2026-12-30
updated: 2026-12-30
task: AB-188
branch: task/ab-188
prs: []
---
# Dispatch names a handoff from another repository

## Goal

Dispatch takes the remote, the base commit and the branch from the task's
latest handoff (`choose_base` in `crates/autobahn-client/src/dispatch.rs`). On
2026-12-12 a task's handoff named another project's repository in
`code.repo`; it had been written from the wrong checkout. Two things went
wrong. With no remote for that repository in the checkout, `find_remote`
failed with only `no remote of <dir> points at <url>`, which did not say the
URL came from a handoff or what to do about it. With such a remote, dispatch
followed the handoff into the wrong repository and gave no sign of it.

## Decisions

- Keep refusing, and do not fall back to HEAD. The owner decided this on
  2026-12-30 (question `AB-188#q1`, answer `refuse`): a fallback conflicts
  with the rule that work is pushed only to a repository someone named
  (AB-192). The earlier version of the task asked for the fallback.
  Reopen if: the owner reverses that answer.
- The refusal names the handoff (id, author, time), its repository, the
  project's repositories when they are known, and two fixes. If the work is
  in that repository, dispatch with `repo_path` set to a checkout of it. If
  the handoff is wrong, `claim_task`, then `write_handoff` with the right
  `code.repo`, a commit pushed there and no `code.branch`, then
  `release_task`. The test
  `a_handoff_from_a_repository_with_no_remote_here_is_refused_naming_it`
  (`crates/autobahn-client/tests/dispatch.rs`) runs that correction through
  the server and dispatches successfully afterwards. Passing `repo_url` is
  not offered as a fix: `choose_base` refuses a `repo_url` that differs from
  the handoff's repository.
- A handoff whose repository is none of the project's still dispatches when
  a remote fetches from it, with a warning in the job's `warnings`. The
  server allows such a handoff (no server change), and the work may really
  be there. "The project's" means its `repo`, or a GitHub `owner/name` in
  its `repos` (`ProjectRepos::foreign`), compared after `normalize_url` so
  an HTTPS and an SSH URL of one repository match. A project with no
  repository gives no warning, and neither does a dispatch with `repo_url`,
  which names its repository.
- An attempt group resolves its repository through `choose_base` when it is
  made (`groups.rs`), so it gets the same refusal and warning. `group_base`
  reads the repository from the group file for each later job. It now
  repeats the warning on each job when the group was made without
  `repo_url` and its repository is none of the project's. Its own
  `find_remote` error already names the group and its repository.
- Dispatch now reads the project's repositories (`crate::project_repos`, one
  `list_projects` call) for a group job as well. Before, a group job did not
  call it.

## Ruled out

- Recommending the client's `pickup` and `checkpoint` as the correction.
  This was not tried: `pickup`'s checkout of the wrong handoff fails into
  `checkout_skipped`, and what `checkpoint` records after that was not
  checked. The error names only the server calls the test exercises.
  Reopen if: someone tests that path.

## What shipped

Commit 1b29d4c on `task/ab-188`: `choose_base` and `group_base` in
`crates/autobahn-client/src/dispatch.rs`, `project_repos` in
`crates/autobahn-client/src/lib.rs`, the group call in
`crates/autobahn-client/src/groups.rs`, and the rule in `docs/design.md`
under the AB-192 remote rules.

Tests:

- `a_handoff_from_a_repository_with_no_remote_here_is_refused_naming_it`:
  refused, the worker never runs, nothing is pushed, the task is `ready`
  with no lease holder, and the error names the handoff, both repositories
  and the fixes. The correction then dispatches.
- `a_handoff_from_another_repository_dispatches_with_a_warning`: the job
  succeeds and pushes to the handoff's repository, and `Dispatcher::job`
  (what `job_status` reads) carries the warning. A handoff naming the
  project's repository as `file://` gets none.
- `a_repository_is_foreign_to_a_project_only_when_it_is_none_of_its` (unit,
  `dispatch.rs`): HTTPS against SSH, `repos`, and a project with no
  repository.

The HTTPS-against-SSH case is covered only by the unit test. The
integration tests use local bare repositories, which have no HTTPS or SSH
form.

Verification on 2026-12-30: the three tests pass, and each fails under its
mutation (listed in the task's handoff). `.autobahn/pre-handoff` printed
`pre-handoff: ok`. `cargo test --locked -p autobahn-client` passed every
target except `supervisor`, where 4 of 301 tests failed at a host load
average of about 220. The failing tests were
`a_burst_at_the_floor_starts_one_job_per_settle_time`,
`extend_job_while_recovery_watches_moves_the_deadline`,
`gateway::a_failed_gateway_job_end_does_not_change_the_outcome` and
`recovery_kills_a_dead_workers_leftover_group`. All four passed when rerun
on their own.
