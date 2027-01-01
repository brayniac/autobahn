---
status: shipped
opened: 2026-12-26
updated: 2026-12-26
task: AB-2518
branch: task/ab-2518
prs: []
---
# Sandboxed dispatch on Linux: sandbox-run in dispatch, the supervisor and the self-test

## Goal

Make `[isolation]` work on Linux, as the Linux isolation design asks
(`docs/journal/2026-12-25-worker-isolation-linux.md`, AB doc
`design/worker-isolation-linux` sections 3 to 6), with the `sandbox-run`
wrapper (`docs/journal/2026-12-26-sandbox-run-linux.md`, AB-2516) and the
bundle push (`docs/journal/2026-12-26-bundle-push-linux.md`, AB-2517).
Before this, `sandbox::prepare_job` refused every Linux dispatch because
`/usr/bin/sandbox-exec` was missing.

## What landed

`crates/autobahn-client/src/sandbox.rs` unless named otherwise:

- `prepare_job` on Linux runs `autobahn-client sandbox-run --check` first
  (`check_sandbox_run`; the new `--check` mode is in `sandbox_linux.rs`).
  It refuses the dispatch, naming what failed, unless the kernel accepts
  every handled Landlock right and scope and a child can make the user,
  PID and mount namespace. The platform-neutral steps are unchanged.
- `linux_ruleset` builds the job's `RulesetSpec` from `LinuxJob`: the
  complement walk with `deny_read`, the token file and the self-test's
  canaries denied and the `read` grants, the worker's program and the
  client binary allowed back; `LinuxJob::write_trees` (worktree, `tmp`,
  `cargo`, `sccache`, `trajectory`, `out`, the agent directory,
  `CARGO_TARGET_DIR` inside the job directory, `supervisors/<id>/extend/`);
  `LinuxJob::unix_sockets` (the job directory and the sandbox directory);
  TCP ports from the new `[isolation] tcp_ports` (`config.rs`, default
  `[80, 443]`), the server URL's and `AUTOBAHN_GATEWAY_URL`'s ports and the
  `ports` grants. It is written to `supervisors/<id>/sandbox/ruleset.json`
  and kept in `spec.json` as `SandboxSpec::ruleset`, with
  `SandboxSpec::runner`, the client binary.
- The worker runs as `<client> sandbox-run --spec <ruleset.json> --
  <program> <args>`. `GitSandbox` (`SandboxSpec::git_sandbox`) replaces the
  profile string in `Repo` (`git.rs`): every local git command in the job's
  tree (the WIP commit, the side branch's commit, the attempt diff, gc's
  status, the bundle) runs under `sandbox-run` on Linux and `sandbox-exec
  -p` on macOS.
- The self-test, `run_selftest_linux`, runs `sandbox-probe` under
  `sandbox-run` with the job's ruleset plus a scratch layout as a write
  tree, with probes 0 to 8 of the design's section 5 (`probe_linux`).
- `extend_job` requests are written in `supervisors/<id>/extend/` on both
  platforms (`jobfiles.rs`, `EXTEND_DIR`); the reader keeps
  `O_NOFOLLOW | O_NONBLOCK`, the regular-file check and the 64 KiB cap, and
  also reads `supervisors/<id>/` for an older client's requests. The macOS
  profile allows writes beneath `extend/` besides its old pattern.
- `push_repo::BUNDLE_FILE` is in `push_repo::OUT_DIR` (`out/`), a write
  tree, and so is the attempt diff's index copy when the job has a sandbox
  (`dispatch::worktree_diff`). This is the AB-2517 follow-up: Landlock
  grants nothing on the job directory itself.
- `cleanup_job` does nothing for a Linux job: no scratch root is writable,
  and the PID namespace ends the job's processes. The AB-186 sweep still
  runs in the supervisor.
- The Linux prompt paragraph is `LINUX_PROMPT_NOTE` (`prompt_note`).
- docs/design.md, "Worker isolation", gains a "Linux" subsection; the macOS
  text is unchanged except where `extend` requests now live.
- The AB-2517 review's required test:
  `a_valid_bundle_of_another_commit_is_refused_and_nothing_is_pushed`
  (`tests/supervisor/bundle_push.rs`), with the debug-only bundle tamper
  `other-commit` (`push_repo.rs`, `swap_in_other_commit`).

## Decisions

- Unix connects are allowed beneath the sandbox directory, not on `r.sock`
  itself. Reason: a Landlock rule on a file names its inode, and a
  supervisor that starts again binds a new `r.sock`; the worker cannot
  create anything in the sandbox directory, which holds no other socket.
  A test in `tests/sandbox/linux.rs` checks no write tree is in, beneath
  or above it:
  `the_ruleset_allows_unix_connects_only_in_the_job_and_to_the_refusal_socket`.
  Reopen if anything else is ever put in the sandbox directory that
  listens.
- `sandbox-run` now skips a write tree that does not exist, as it did a
  read path (`sandbox_linux.rs`, `build_ruleset`; a symlink is still an
  error). Reason: gc's status of a kept worktree runs under the ruleset
  after the job's end removed `tmp` and the others, and the self-test runs
  before the supervisor makes the worktree. A missing tree gets no rule,
  so nothing beneath it is allowed.
- The bundle goes in a writable subdirectory, `out/`, which dispatch makes
  before the worker starts. A write grant on a file made beforehand was
  ruled out: git writes the bundle through `<file>.lock` and a rename,
  which needs the right to make a file in the directory.
- Probe 7 checks every capability set, the bounding set included, not only
  the effective one. Measured: with `no-cap-drop`, the effective set was
  already empty after `exec` (a non-root uid's exec clears it), so a
  `CapEff`-only probe passed the mutant.
- The namespace check runs in a `sandbox-run --check` child process, not
  in the dispatcher. Reason: forking a multi-threaded tokio process to
  call `unshare` is unsafe to do in general; the child process is the
  binary that will make the namespaces.
- sccache's socket is `sccache/server.sock` on Linux, in a write tree:
  nothing can be made in the job directory itself. macOS keeps
  `sccache.sock`.
- The client binary is a read grant on Linux: the shims and the self-test
  run it in the sandbox, and it can be under a denied path (any of `/home`
  when `$HOME` is elsewhere, as in the tests).
- Test hooks: `DispatchHooks::sandbox_env` (environment for the check and
  the self-test, so `AUTOBAHN_SANDBOX_RUN_MUTANT=reject-resolve-unix`) and
  `DispatchHooks::sandbox_selftest_mutant` (`mutate_selftest_spec`), both
  read only by debug builds.
- `tests/sandbox.rs` became two modules: the macOS tests moved unchanged to
  `tests/sandbox/macos.rs`, and `tests/sandbox/linux.rs` is new.

## Measured

On this Linux machine (kernel `7.2.12+deb13-amd64`), with
`AUTOBAHN_TEST_REQUIRE_SANDBOX_RUN=1`:

- `cargo test -p autobahn-client --test sandbox`: 8 passed. The control
  (each of probes 1 to 8 fails outside the sandbox), the self-test under
  the job's ruleset, eleven mutants (probes 0 to 5 and 8 by a ruleset
  change; 6 by `no-pid-namespace`; 7 by `no-no-new-privs`, `no-cap-drop`
  and `map-root`), each failing exactly its probe; the `RESOLVE_UNIX`
  refusal by the check and the self-test; `cat` of a denied client.toml
  gives `Permission denied` (`EACCES`) while a worker's client still
  answers `initialize`, and a non-worker client refuses (the AB-2361
  fallback needed no change); git under the ruleset commits in the
  worktree, writes a bundle in `out/` and cannot write one in the job
  directory.
- `cargo test -p autobahn-client --test dispatch` (corrected by AB-5451,
  2027-01-01: this binary's hygiene scrub removed
  `AUTOBAHN_TEST_REQUIRE_SANDBOX_RUN` then, so the variable did not apply to
  this run; the results below show the tests ran) with
  `an_isolated_linux_worker_runs_sandboxed_and_still_hands_off`,
  `a_failing_linux_selftest_refuses_the_dispatch` and
  `a_kernel_without_resolve_unix_refuses_the_dispatch`: 3 passed. The stub
  worker's canary read, writes to the state directory, `$HOME`, `/tmp` and
  the job directory itself were denied; its unix connects to a listener in
  the test's directory and to `<state_dir>/leads/tmux.sock` gave `EACCES`
  (probe 3's `PASS`), and neither listener saw a connection; `gcloud`,
  `aws` and `gh` exited 126 and are in the job's warnings; its own client
  answered `initialize`, `job_status` and `list_workers` with no token in
  its config copy; the branch was pushed with the worker's commit and the
  supervisor's commit of `left.txt`.
- `cargo test -p autobahn-client --no-fail-fast`, twice: every target
  passed except one timing test in `tests/supervisor.rs` per run, a
  different one each time (the AB-195 sweep race, then
  `roles::token_files_left_on_a_done_job_are_revoked_by_a_later_pass`
  waiting 15 s). Neither touches the sandbox, and each passed 3 of 3 alone.
- `cargo test -p autobahn-client --test supervisor bundle`: 8 passed. With
  the tip check in `BundlePush::load` replaced by `if false && ...`, the new
  test failed (something was pushed); restored.

## Ruled out

- A rule on `r.sock` itself: see Decisions.
- A write grant on a bundle file made beforehand: see Decisions.
- Writing the bundle to standard output (AB-2517's other option): the
  `out/` directory works and keeps the file refusals AB-2517 tests.

## Left to do

- AB-2519: acceptance probes from a real sandboxed Linux dispatch with
  Claude Code and pi (only stub workers ran here), including whether
  Claude Code, cargo and a test suite need `/tmp` or `/dev/shm`, and the
  NSS and `crontab`/`at` checks of the design's section 3.
- The macOS tests were not run (no macOS machine in this job); the macOS
  code changed only in the `extend/` allow, the `GitSandbox` type and the
  diff index's place for a sandboxed job.
