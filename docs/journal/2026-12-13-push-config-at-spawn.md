---
status: shipped
opened: 2026-12-13
updated: 2026-12-13
task: AB-191
branch: task/ab-191
prs: []
commits: [0e41cb5, 7f78eab, 5037d13, 3b2a721, 9a87a8f]
---
# Refuse push configuration a worker can leave behind, at spawn

Status: shipped.

## Goal

AB-39 ([2026-12-13-dispatch-push-hardening.md](2026-12-13-dispatch-push-hardening.md))
compares a job's push URLs before the push with those read at spawn. Nothing
restores the repository's config after a job, so a `remote.<r>.pushurl` or
`url.<base>.pushInsteadOf` one worker set was read by the next job at spawn
(or by a job spawned while that worker ran) and that job pushed there.
`core.sshCommand` and `remote.<r>.receivepack` redirect a push without
changing a URL and were not compared at all.

## What landed

- `Repo::push_transport` (`crates/autobahn-client/src/git.rs`) reads
  `core.sshCommand` and `remote.<r>.receivepack` with their scopes from
  `git config --show-scope -z --list`; `PushTarget.transport` records them at
  spawn.
- `dispatch::check_push_config` (`crates/autobahn-client/src/dispatch.rs`),
  called from `supervisor::prepare` right after the push target is read,
  refuses a push URL whose `normalize_url` differs from the fetch URL of the
  job's own remote (`Spec.remote`), and a
  `local` or `worktree` scope `core.sshCommand` or `receivepack`, unless
  client.toml's new `[push]` table (`config::PushConfig`, copied into
  `Spec.push`) lists the value.
- The push URLs checked are those of the remote the branch pushes to, which
  `remote.pushDefault` or `branch.<b>.pushRemote` can make another remote.
  The first version compared that remote's push URLs with its own fetch URL,
  so a worker's `git remote add fork X; git config remote.pushDefault fork`
  sent the next job's push to X with no warning (found in review of 6b5f8be).
- `check_remote_unchanged` also compares the two values with those read at
  spawn before every push.
- `docs/design.md` (push target section), README (`[push]`), CHANGELOG.

## Decisions

- Option 1 of the three in AB-191 (refuse at spawn unless the client config
  opts in), extended to `core.sshCommand` and `receivepack`. It covers the
  left-behind case and the concurrent-spawn case with one check, because both
  are a value present at spawn. A https fetch URL with an ssh push URL for the
  same repository normalises to the same string and needs no entry, so the
  common legitimate `pushurl` is not refused.
- The opt-in is in client.toml, not the repository's config. A worker can
  write the repository's config, so an opt-in key there would be one more
  `git config` for it.
- Push URLs in `[push] urls` are compared after `normalize_url`; the other two
  lists exactly, since they are commands.
- Only `local` and `worktree` scope values are refused. `--show-scope` reports
  an included file with its includer's scope, so an `include.path` from
  `.git/config` is covered. Global and system values are the user's account
  setup; refusing them would make every user with a global `core.sshCommand`
  list it.
- A `no_push` job (a maintainer sweep's triage) skips the spawn check: it
  pushes nothing (`a_no_push_job_is_not_refused_for_a_push_url`).
- A job state file without `transport` reads it as unset. A supervisor
  started before the upgrade keeps its own code, so no running job is
  affected.
- A `remote.pushDefault` or `branch.<b>.pushRemote` naming another remote is
  handled by the same `[push] urls` list rather than its own refusal: what
  matters is the URL the push reaches, and a deliberate fork setup lists the
  fork's URL once. `remote_push_default_decides_where_the_job_pushes` now
  lists the fork in `[push] urls`.
- A refused spawn of a job that waited in its worker's queue is not returned
  by `dispatch`, which already returned Ok; the job ends failed with the
  refusal (`job_status`, `wait_job`) and the task goes back to the state it
  was dispatched from.

## Ruled out

- Option 2, recording each repository's push URLs at the end of every job
  and refusing a spawn that differs while a "config: changed" report covers
  them: it needs a per-repository record outside the job directories, a way
  for the user to accept a deliberate change, and it does not cover the first
  job. Reopen if a refusal at spawn proves too strict for repositories that
  legitimately push elsewhere and change it often.
- Option 3, pinning the push with `-c` overrides: pinning to the spawn values
  does not help when the spawn values are the stale ones, and pinning to the
  fetch URL with `core.sshCommand` cleared breaks the common
  fetch-over-https, push-over-ssh setup and a deliberate per-repository ssh
  key. Reopen if dispatch gets a per-project push URL from the server to pin
  to.

## Verification

On macOS with git 2.54.0, `GIT_CONFIG_*` unset:
`cargo test -p autobahn-client --test dispatch -- push receivepack ssh_command pushurl`
passes 31 tests, including the new
`a_pushurl_left_by_an_earlier_job_does_not_receive_the_next_push`,
`a_push_instead_of_in_the_repository_config_is_refused_at_spawn`,
`a_worker_set_receivepack_is_refused_before_pushing`,
`a_worker_set_ssh_command_is_refused_before_pushing` and
`a_receivepack_in_the_repository_config_needs_client_toml`.

After the review fixes: `a_push_default_naming_another_remote_is_refused_at_spawn`
fails on 6b5f8be (the fork receives `task/web-2`) and passes now.
`an_ssh_command_in_the_repository_config_needs_client_toml` fails with the
`core.sshCommand` refusal removed from `check_push_config`.
`tests/push_transport.rs` (its own binary, because it sets
`GIT_CONFIG_GLOBAL`) fails with `ScopedValue::in_repository` returning true
for every scope, and with `push_transport` keeping the first entry instead of
the last.

Mutation: with the `check_push_config` call removed from `supervisor::prepare`,
the first two fail because the second job's `task/web-2` branch is in the
other repository (the behaviour on main); with the transport comparison in
`check_remote_unchanged` disabled, the two worker-set tests fail.

At 5037d13, `cargo fmt --all -- --check` and
`cargo clippy --workspace --all-targets -- -D warnings` pass, and
`cargo test --workspace` reports 937 passed, 0 failed.

## Left to do

- A fetch URL (`remote.<r>.url`, `url.<base>.insteadOf`) a worker left in the
  repository's config is still read at the next spawn and pushed to. A task
  with a handoff is protected by `find_remote` matching the handoff's
  `code.repo`; a task without one uses the default remote whatever its URL.
  Reopen with an anchor for the URL outside the repository config, such as a
  repository URL recorded on the project.
- Other config that can redirect a push or run a program during it is not
  checked: `core.gitProxy`, `remote.<r>.proxy`, `http.proxy`,
  `remote.<r>.vcs`, credential helpers. `docs/design.md` lists them.
- The optional test from the AB-39 review for the `is_file()` check on the
  temporary record in `shared_state.rs` was not written.
