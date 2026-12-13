---
status: shipped
opened: 2026-12-13
updated: 2026-12-13
task: AB-192
branch: task/ab-192
prs: []
commits: [5c22751, 0fe350f]
---
# Anchor a dispatched job's remote to the project's repository URL

Status: shipped.

## Goal

AB-191 ([2026-12-13-push-config-at-spawn.md](2026-12-13-push-config-at-spawn.md))
refuses a push URL that differs from the job remote's fetch URL, and trusts
the fetch URL. Its "Left to do" records the gap: a `git remote set-url origin
<other>` or a `url.<base>.insteadOf` one job's worker leaves in the
repository's config made the next dispatch of a task with no handoff push
`task/<ref>` to `<other>`, because `Dispatcher::prepare` used
`Repo::default_remote` whatever its URL. A task with a handoff was already
protected: `find_remote` requires a remote whose fetch URL is the handoff's
`code.repo`.

## What landed

- `crate::project_repo` (`crates/autobahn-client/src/lib.rs`), moved out of
  `Client` so dispatch can call it with the worker's tracker: the `repo`
  recorded on the task's project, from `list_projects`.
- `Dispatcher::dispatch_with` (`crates/autobahn-client/src/dispatch.rs`)
  looks it up before `prepare`, except for a `no_push` job. In `prepare`, a
  task with no handoff in a project with a `repo` uses `find_remote(repo,
  project_repo)` in place of `default_remote`, and the dispatch is refused
  with "the task's project records repository <url>, ..." when no remote
  fetches from it. `git remote get-url` applies `insteadOf`, so a rewrite is
  seen.
- `Spec::remote_url` (`crates/autobahn-client/src/jobfiles.rs`): the URL the
  remote was chosen by (`code.repo`, else the project's `repo`).
  `supervisor::prepare` compares the remote's fetch URL with it at spawn,
  before `check_push_config`, so a job queued behind a busy worker is refused
  if another worker changed the remote in the meantime: "remote <r> fetches
  from <url>, not from <url>, the repository dispatch chose it for".
- `docs/design.md` (push target section and the spec field list), CHANGELOG.

## Decisions

- Anchor: the project's repository URL on the server, the first option in
  the task. `pickup` and `complete` already resolve the remote of a task
  with no handoff from it (`lib.rs`, `Client::pickup` and
  `Client::cleanup`), so dispatch now agrees with them, and it is outside
  anything a worker can write. It also covers the first job in a
  repository.
- The refusal is at dispatch, before the worktree exists, for the common
  case, and the same comparison runs at spawn for a queued job. The check at
  spawn also applies to a task with a handoff, whose remote was resolved from
  `code.repo` at dispatch and not checked again at spawn before.
- A `no_push` job (maintainer triage) is not anchored: `maintain` runs it in
  its `--repo` directory, else its working directory
  (`crates/autobahn-client/src/maintain/mod.rs`), which need not be a clone
  of the project's `repo`, and it pushes nothing.
- A project with no `repo` keeps the old behaviour (default remote, no
  check). Refusing would block every such project; a warning on every
  dispatch was not added because it would repeat on every job of a project
  that will not set one. The CHANGELOG and design.md say the protection
  needs a recorded `repo`.
- A checkout with several remotes now uses the one matching the project's
  `repo` even when the current branch tracks another
  (`a_task_with_no_handoff_pushes_to_the_projects_repository`). This matches
  `pickup`.

## Ruled out

- The fetch URL recorded by the previous job in this repository (the
  task's second suggestion): it does not cover the first job, job records
  are removed by `gc`, and a deliberate remote change would need a way for
  the user to accept it. Reopen if many projects have no `repo` and setting
  one is not acceptable.
- Checking `core.gitProxy`, `remote.<r>.proxy`, `http.proxy`
  (and `http.<url>.proxy`), `remote.<r>.vcs` and credential helpers
  (`credential.helper`, `credential.<url>.helper`) at repository scope, the
  task's lower-priority list. Not done here: several are URL-scoped keys,
  so `push_transport`'s fixed-key read and the exact-value `[push]` lists
  would need a key-pattern scheme and a new list each, which is larger than
  this change. They stay listed in `docs/design.md` as config that can
  still redirect a push or run a program. Reopen as its own task.

## Verification

On macOS with git 2.54.0 and `GIT_CONFIG_*` unset:

- `cargo test -p autobahn-client --test dispatch -- fetch_url_left
  instead_of_in_the_repository_config_is_refused_at_dispatch
  no_handoff_pushes_to_the_projects` passes 3 tests. With
  `dispatch.rs`, `jobfiles.rs`, `supervisor.rs` and `lib.rs` restored from
  2af1e5d (main), all three fail: the first two because `task/web-2` is in
  the other repository ("dispatched; the job ended Succeeded"), the third
  because `task/web-1` went to the upstream remote.
- `cargo test -p autobahn-client --test supervisor --
  a_queued_job_is_refused_when` passes. With the spawn comparison disabled
  (`spec.remote_url.as_ref().filter(|_| false)`), the queued job starts and
  the test fails waiting for it to finish.
- At 0fe350f (later commits change docs and one comment),
  `cargo fmt --all -- --check` and
  `cargo clippy --workspace --all-targets -- -D warnings` pass, and
  `cargo test --workspace` reports 944 passed, 0 failed.

## Left to do

- The repository-scope proxy, `vcs` and credential-helper keys above.
- A project with no `repo` is unprotected against a left-behind fetch URL.
