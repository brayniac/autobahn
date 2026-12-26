---
status: shipped
opened: 2026-12-26
updated: 2026-12-26
task: AB-2517
branch: task/ab-2517
prs: []
commits: [88c7431]
---
# Bundle push: a sandboxed Linux job's work leaves through a verified bundle

## Goal

Replace the push from a sandboxed job's clone on Linux, as the Linux
isolation design requires (`docs/journal/2026-12-25-worker-isolation-linux.md`,
AB doc `design/worker-isolation-linux` section 4, "The push"). Landlock cannot
re-deny the clone's `.git/config` or hooks inside the writable worktree, so a
worker could set `core.sshCommand`, `url.<x>.pushInsteadOf`,
`credential.helper`, `remote.<r>.uploadpack` or a hook and have the
supervisor's push outside the sandbox run it with the user's credentials.
Wiring `sandbox-run` into dispatch is AB-2518.

## What landed

`crates/autobahn-client/src/push_repo.rs`, called from `dispatch::finish`,
`supervisor::push_side_branch`, `supervisor::check_pushed` and `prepare`:

- In `prepare`, after the push target is read and checked and before the
  worker starts, `push_repo::create` makes `supervisors/<id>/push.git`:
  `git init --bare --template=`, `objects/info/alternates` naming the
  shared repository's objects, `core.hooksPath=/dev/null`, and the remote's
  URL, push URLs and in-repository transport (`core.sshCommand`,
  `remote.<r>.receivepack`) as the job's tree resolves them then.
- After the supervisor's commit, `BundlePush::load` names the commit with
  the per-worktree ref `refs/worktree/autobahn-push` and runs
  `git bundle create <job dir>/out.bundle refs/worktree/autobahn-push ^<base>`
  in the job's tree, under the job's sandbox like every local git command
  there. Outside, the bundle is opened with `O_NOFOLLOW | O_NONBLOCK`,
  refused unless `fstat` says it is a regular file of at most 4 GiB, and
  copied into `supervisors/<id>/push.bundle`. Then `git bundle unbundle`
  runs `index-pack` on the copy, and `git fetch` from it names the tip
  `refs/job/tip` in the bare repository and checks it is connected. The
  tip must be the commit made. When the tip is the base commit or one of
  its ancestors, no bundle is made: its objects are the shared repository's.
- The shared repository's `refs/remotes/<remote>/*` are copied into the
  bare repository, so the handoff-history check there leaves out published
  commits as it does in the tree. That check, `check_remote_unchanged`,
  `choose_push`, every push (fast-forward, replace and its backup, side
  branch) and `ls-remote` then run in the bare repository. The stop path's
  side branch and the fallback's `check_pushed` do the same.
- `Repo::open_bare` (`git.rs`) runs git with `GIT_DIR` set and hooks off.
- Job end removes the bundle, its copy and the bare repository.
- `Sup::bundle_push` chooses the path: a job whose spec has a sandbox on
  Linux, or, in a debug build, a job with the `bundle_push` test hook.
  macOS keeps pushing from the clone (design open question 6). On Linux no
  sandboxed job runs until AB-2518, because `sandbox::prepare_job` still
  requires `sandbox-exec`.
- gc's `confirm_on_remote` ran `ls-remote` in a sandboxed job's own clone,
  outside the sandbox, which reads the clone's config. Its `ls-remote` now
  runs in the shared repository, which holds the same remote; the count
  stays in the clone (`gc.rs`, `commits_not_on_remote`).

## Decisions

- The bare repository is made before the worker starts, from the job's
  tree as `prepare` reads it. The push target in `state.json` holds
  redacted URLs, so it cannot be the source: a URL with credentials in it
  would lose them. The shared repository's config read at finish was not
  used either. An unsandboxed job's worker can write that config, and the
  acceptance test runs unsandboxed. Reopen if a remote's URL must be able
  to change during a job.
- `git bundle unbundle` before the fetch. Measured: `git fetch` from a
  bundle with one byte flipped in its pack exited 0 and wrote the ref when
  the wanted commit was already reachable through the alternates. Fetch
  then reads no pack. In the unsandboxed test the worker's commit is in the
  shared repository, so the corrupt-bundle test passed only after this
  change. In a real sandboxed clone the new objects are only in the clone.
  The fetch is still not trusted to read the pack.
- The bundle is copied into the supervisor directory before git reads it.
  The worker can write the job's tree, so it could swap the file between
  the checks and the read. The copy is what `unbundle` and `fetch` read.
- `^<base>` keeps the bundle to the job's new commits. A ref the worker
  forged in its clone cannot shrink the bundle, because only the base the
  supervisor recorded is excluded.
- `bundle_push` and `bundle_tamper` (`symlink`, `fifo`, `corrupt`) are
  supervisor `Hooks`, read only in debug builds, as the other test hooks
  are.

## Measured

`cargo test -p autobahn-client --test supervisor bundle_push`: 7 passed
(`crates/autobahn-client/tests/supervisor/bundle_push.rs`):

- `a_poisoned_config_runs_nothing_and_the_bundle_push_lands`: the worker
  sets `core.sshCommand`, `url.ssh://evil.example/x.git.pushInsteadOf`,
  `credential.helper`, `remote.origin.uploadpack`,
  `remote.origin.receivepack`, a `pre-push` hook and `core.hooksPath`, each
  naming a marker script. The branch is on the bare remote with the
  worker's file, and no marker exists.
- `a_poisoned_config_stops_the_push_from_the_tree` is the control: with
  the old path, the same worker's branch is not pushed, because the push
  URL check refuses it. So the test above fails on the old path.
- `an_upload_pack_in_the_config_runs_only_on_the_push_from_the_tree`: with
  only `remote.origin.uploadpack` set, the old path runs the marker. Its
  `ls-remote` in `choose_push` reads the key, and `check_remote_unchanged`
  does not check it. The bundle path runs nothing.
- `a_tampered_bundle_is_refused_and_nothing_is_pushed`: a symlink, a FIFO
  and a corrupt bundle each fail the job. The error and the handoff name
  the reason ("is a symlink", "is a FIFO, not a regular file", "the bundle
  did not verify"), and the remote's refs are unchanged.
- `the_side_push_goes_through_the_bundle` (`PushPlan::Side`) and
  `the_stop_paths_side_branch_goes_through_the_bundle` (SIGTERM) push the
  side branch with the poisoned config and run no marker.
- `a_committed_handoff_file_is_refused_on_the_bundle_path`.

A unit test in `push_repo.rs` covers the copy's refusals of a symlink, a
FIFO and a file over the cap.

## Ruled out

- Writing the bundle to standard output rather than a file, which would
  leave nothing in the worker's reach. `Repo::git` returns text, and the
  task asks for the file refusals. Reopen if AB-2518 cannot give the
  sandboxed git a place to write the file.
- `fetch.fsckObjects` on the fetch. `index-pack` already checks every
  object's hash, and fsck's format checks can refuse commits that real
  repositories hold.

## Left to do

- AB-2518: Landlock grants nothing on the job directory itself, so git
  under `sandbox-run` cannot create `<job dir>/out.bundle`. AB-2518 must
  either grant write on a file that is made beforehand or move
  `push_repo::BUNDLE_FILE` into a writable subdirectory such as `tmp/`.
  It must also run the bundle step under `sandbox-run`: `Repo::with_sandbox`
  still runs `sandbox-exec`.
- macOS: whether to use the bundle push there too (design open question 6,
  "not now").
