---
status: shipped
opened: 2026-12-26
updated: 2026-12-26
task: AB-2516
branch: task/ab-2516
prs: []
commits: [f099e07]
---
# sandbox-run: the Linux sandbox wrapper and its ruleset builder

## Goal

Build the primitive the Linux isolation design chose
(`docs/journal/2026-12-25-worker-isolation-linux.md`, AB doc
`design/worker-isolation-linux` sections "Summary", 2, 3 and 4): an
`autobahn-client sandbox-run --spec <file> -- <program>` wrapper, the
counterpart of `sandbox-exec -p <profile>`, and the builder of its Landlock
ruleset. Wiring it into dispatch, the supervisor's git and the self-test is
AB-2518; the bundle push is AB-2517.

## What landed

`crates/autobahn-client/src/sandbox_linux.rs`, wired in
`crates/autobahn-client/src/main.rs`:

- `sandbox-run` reads a `RulesetSpec` (JSON), checks the kernel accepts
  every handled right (fs bits 0 to 16, so `RESOLVE_UNIX`; TCP connect;
  both scopes), then `unshare(CLONE_NEWUSER | CLONE_NEWPID | CLONE_NEWNS)`
  with the caller's uid and gid mapped to themselves, and forks the
  namespace's init. The init sets `PR_SET_PDEATHSIG`, makes mounts private,
  mounts a fresh `/proc`, forks the program, forwards SIGTERM, SIGINT and
  SIGHUP to it, reaps every child, and exits with the program's status; the
  kernel then kills the rest of the namespace. The outer process forwards
  the same signals to the init and exits with its status.
- Before exec the program's process builds the ruleset, drops the bounding
  set and the ambient set, sets `no_new_privs`, installs a seccomp filter
  that returns `EPERM` for `add_key`, `request_key` and `keyctl` (x86_64 with
  x32 and i386, aarch64 with 32-bit ARM; any other ABI is killed), calls
  `landlock_restrict_self`, and clears its effective, permitted and
  inheritable sets with `capset`.
- Refusal: exit 125 with a message naming each right the kernel rejects
  (tried one at a time), or saying Landlock is unavailable, or that a user
  namespace could not be made. The program is never started unrestricted.
  Off Linux, `sandbox-run` exits 125 saying it is Linux only.
- `read_rules` (the complement walk) and `job_spec`: reads allowed beneath
  every top-level entry but `/home`; beneath `$HOME` each entry not denied,
  recursing into entries that hold a denied path; `READ_DIR` only on
  directories with nothing denied beneath (design open question 4, answer
  a). The deny list is `sandbox::HOME_SECRET_DIRS` and `HOME_SECRET_FILES`
  (made `pub(crate)`), the new `LINUX_HOME_SECRET_DIRS` (`~/.mozilla`,
  `~/.config/{google-chrome,chromium,BraveSoftware,microsoft-edge}`,
  `~/.config/sccache`), the macOS profile's name patterns, and the caller's
  absolute denies (`deny_read`, the token file, the canary). `read` grants
  are added back as rules. Writes: the given trees, plus `WRITE_FILE` only
  beneath `/dev`.

## Decisions

- Properties the spec does not express (PID namespace, `no_new_privs`, the
  capability drop, the uid map, seccomp, the kernel check) are mutated for
  tests through `AUTOBAHN_SANDBOX_RUN_MUTANT`, which only a debug build reads
  (`cfg!(debug_assertions)`) and which is removed from the program's
  environment. Reason: a spec field that turns off the PID namespace would
  be a way to weaken a release build by mistake. The scopes are spec fields
  (`scope_abstract_unix`, `scope_signal`, default true), as the task asks.
  Reopen if AB-2518's self-test needs mutants against a release build.
- The init stays outside the Landlock domain, so the program cannot signal
  or ptrace it: `kill(1, 0)` gives `EPERM` (test `signals_outside_fail`).
- The ruleset is built in the program's process after `/proc` is mounted.
  Landlock rules attach to inodes, so a rule opened before the mount would
  name the host's `/proc`, not the namespace's.
- Symlinks get no rule. `open(O_PATH)` follows a final symlink, so a rule
  on `~/link -> ~/.ssh` would grant `~/.ssh`. Rule paths are opened with
  `O_NOFOLLOW`; a path through a symlink is allowed where its target is.
- Explicit denies and `~/.claude*` directories split their ancestors
  whether or not the denied path exists, so a denied path made later is
  unreadable. The name patterns beneath `~/.config` split only a directory
  where a match exists now; a matching file made later in an allowed tree is
  readable (the design's section 3 difference from macOS).
- Every entry of `/home` but the one leading to `$HOME` is denied, so other
  users' homes are not readable, and `/home` itself is never listed when
  `$HOME` is elsewhere.
- `/dev` gets `WRITE_FILE` only (changed in the commit that adds this
  entry). `IOCTL_DEV` was tried and dropped to keep to "write-only": a
  device the program opens itself under `/dev` takes no driver ioctls.
  Descriptors inherited from outside are not affected. Reopen if AB-2519's
  acceptance finds a tool that needs them.
- Read paths that do not exist when `sandbox-run` starts are skipped (the
  walk ran earlier); write and device trees must exist.

## Measured

On the probed machine (kernel `7.2.12+deb13-amd64`), with
`AUTOBAHN_TEST_REQUIRE_SANDBOX_RUN=1 cargo test -p autobahn-client --test
sandbox_run`, 17 passed. Each test checks the property and its mutant: a
canary read `EACCES`, `stat` ok; a write outside the write trees `EACCES`;
renaming the worktree `EACCES`; hard-linking the canary into the worktree
`EXDEV`; a pathname socket outside the allowed trees `EACCES`; an abstract
socket the test bound `EPERM`; TCP to a port not allowed `EACCES`, to an
allowed one ok; `kill(<test pid>, 0)` fails and `kill(1, 0)` is `EPERM`;
`/proc` lists `[1, 2]`; `NoNewPrivs: 1` and every `Cap*` line zero; uid
unchanged; a `setsid sleep` child is gone when `sandbox-run` returns;
`keyctl`, `add_key` and `request_key` give `EPERM`; with
`reject-resolve-unix` it exits 125 naming `RESOLVE_UNIX`.

One finding in the hard-link mutant: giving the canary directory the
worktree's write rights was not enough. The job directory also has
`RESOLVE_UNIX`, so the link would gain a right, and Landlock still returned
`EXDEV`; the mutant adds the socket right too
(`crates/autobahn-client/tests/sandbox_run.rs`, `canary_hard_link_refused`).

Unit tests in `sandbox_linux.rs` cover the walk on a scratch root with
`.ssh/`, `.config/gh/`, `.config/foo/api-token`,
`.claude-x/autobahn-worker-token`, `a.pem` and ordinary files, the grants,
`job_spec`, and `check_kernel` with a kernel that rejects `RESOLVE_UNIX`.

## Ruled out

- Building the ruleset in the outer process before `unshare`, to report
  rule errors before forking: the `/proc` rule would name the wrong inode
  (see Decisions).
- A spec field to turn off the PID namespace for the mutants: see Decisions.

## Left to do

- AB-2518: call `job_spec` at dispatch and `sandbox-run` for the worker and
  the supervisor's git, and the self-test.
- The integration tests skip, after checking the refusal, where
  `sandbox-run` refuses (a kernel without `RESOLVE_UNIX`, or no
  unprivileged user namespaces), unless
  `AUTOBAHN_TEST_REQUIRE_SANDBOX_RUN=1`. Whether rack-ci's `x86` target runs
  them or skips them is not known.
