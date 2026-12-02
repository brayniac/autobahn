---
status: shipped
opened: 2026-12-01
updated: 2026-12-02
task: AB-45
branch: task/ab-45
prs: [6]
---
# Test hygiene: fail on leftovers, audit process-global state

## Goal

A test run fails if it leaves a temp directory, a registered worktree or a
child process behind, or writes outside its temp dir. Plain `cargo test
--workspace` passes on a machine whose environment sets `GIT_CONFIG_*`. The
globals in both crates are listed with whether parallel tests can interfere.

## What landed

- `test-support/hygiene.rs`, included by every test binary in both crates
  (`#[path]` module; `crates/*/tests/*.rs`, `tests/sim/main.rs`, and the
  `cfg(test)` unit-test binaries, except the autobahn-types unit tests, which
  are pure and do not include it). Before `main` it removes `GIT_CONFIG_*`,
  `GIT_DIR`-style variables and `AUTOBAHN_*`, and points `TMPDIR`, `HOME`,
  `XDG_CONFIG_HOME` and `XDG_STATE_HOME` into one sandbox directory. At exit it
  fails the run (exit 101, with a report) if the sandbox temp, home or XDG
  directories are not empty, the real repository has a worktree registered inside
  the sandbox or a config line naming it, or a non-zombie process is alive that
  descends from the test process or has the sandbox path in its command line,
  or `ps` cannot be run.
  The sandbox name is `autobahn-test-<pid>-<random>` and a path matches only
  when the next character is not part of a file name, so a sibling sandbox
  does not match. It then kills what it found, runs `git worktree remove
  --force` for worktrees inside the sandbox (it never prunes the repository's
  other entries) and deletes the sandbox.
- On Linux, `init` sets `PR_SET_CHILD_SUBREAPER`, so a `nohup`/double-forked
  child that does not name the sandbox is re-parented to the test process and
  found. macOS has no subreaper: there a detached child that does not name the
  sandbox in its arguments is re-parented to launchd and is not detected. The
  Linux `detached` probe is `cfg(target_os = "linux")`. Before CI, the module
  was only type-checked for Linux (`rustc --edition 2024 --target
  aarch64-unknown-linux-gnu --crate-type lib --emit=metadata
  test-support/hygiene.rs -D warnings`, exit 0). The first Linux run was
  rack-ci on PR #6 (pi target, aarch64), at 49445ed: `rack-ci/test` passed,
  including `each_kind_of_leak_fails_the_run` with the `detached` probe,
  `cancel_kills_the_workers_children` and
  `a_normal_exit_kills_the_workers_background_children` (the `rack-ci/test`
  commit status on 49445ed; log in the rack's SystemsLab, experiment
  01a237ea-6cc6-7165-f0e5-1d58f59f1f11, not public).
- The subreaper keeps a killed grandchild as an unreaped zombie of the test
  process, and `kill -0` succeeds on a zombie. The `alive` helper in
  `crates/autobahn-client/tests/dispatch.rs` therefore reads `ps -o stat=`
  and counts a zombie as gone; with `kill -0`,
  `cancel_kills_the_workers_children` and
  `a_normal_exit_kills_the_workers_background_children` would fail on Linux.
  Checked on macOS with an unwaited child: `kill -0` succeeded and `alive`
  returned false.
- `crates/autobahn-client/tests/leftovers.rs` runs a test binary again for each
  kind of leak (tmpdir, HOME, XDG_STATE_HOME, worktree, an unwaited direct
  child, a double-forked process that names the sandbox; a `nohup`'d process
  that does not, on Linux) and asserts the run fails with the matching message. This is the
  mutation check, kept as a test. The worktree probe uses a scratch repository
  named by `HYGIENE_REPO`, so no test touches the developer's repository.
  `a_sibling_sandbox_is_not_a_leak` checks the process selection against a
  sibling sandbox with a longer name.
- Test `git` helpers use `hygiene::git_command`. The variables are already
  removed process-wide before `main`, so its `env_remove` calls find nothing
  to remove in these binaries.

## Globals

| Where | What | Parallel tests can interfere? | Disposition |
| --- | --- | --- | --- |
| `shared_state.rs` `JOB_BRANCHES` | `Mutex<BTreeMap<(common git dir, branch), values>>` | No: the key includes the repository's common git dir, and every test uses its own temp repository. Entries are removed by `forget_job_branch`; unforgotten ones stay for the process. | Kept; test `job_branch_memory_is_per_repository` pins the keying. |
| `dispatch.rs` `new_job_id` `static N: AtomicU32` | Job id counter | No: ids also carry the time and pid; only uniqueness matters. | Kept. |
| `config.rs` `Config::default_path`: `AUTOBAHN_CONFIG`, `XDG_CONFIG_HOME`, `HOME` | Env read | Only if a test sets them (none does); an unset one would read the developer's real file. | `hygiene.rs` points `HOME`/`XDG_CONFIG_HOME` into the sandbox and clears `AUTOBAHN_*`; a write there fails the run. |
| `git.rs` `Repo::open`: `GIT_SSH_COMMAND`, `GIT_SSH` | Env read | Process env is constant during a run. | Kept. |
| `git.rs` `run`: `std::env::vars_os()` for billing variables | Env read | Same. | Kept. |
| `git.rs`/`config.rs` git subprocesses inherit `GIT_CONFIG_*` | Inherited env | Yes across machines, not between tests: `core.hooksPath` from the dispatcher overrode the repository's hooks in 15 tests. | Cleared once before `main` by `hygiene.rs`; production code is unchanged (it must honour the user's git env). |
| `main.rs` (client): `HOME`, `current_dir`, `vars`, `WORKER_ENV` | Env read | Binary entry point; tests run the binary with an explicit env. | Kept. |
| server `main.rs` `Cli` (clap `env =`): `AUTOBAHN_DB`, `AUTOBAHN_LISTEN`, `AUTOBAHN_ALLOWED_HOSTS` | Env read in `Cli::try_parse_from` (unit test) | Only if set in the developer's environment. | `hygiene.rs` clears `AUTOBAHN_*`. |
| server `main.rs`: `AUTOBAHN_METRICS_EXCLUDE_PROJECTS` | Env read | Unit tests call `env_exclude` with a value, not the environment. | Kept. |
| server `tests/sim/main.rs`: `SIM_SEEDS`, `SIM_SEED` | Env read | Read-only; set by the person or CI. | Kept. |
| `tracing_subscriber ... .init()` in both `main.rs` | Global subscriber | Only in the binaries; tests do not call `main`. | Kept. |
| `dispatch.rs`, `tracker.rs` `Mutex::new` | Fields of `Dispatcher`/`Tracker` | No: per instance, not static. | n/a |
| `&'static str` returns in both crates | Not state | n/a | n/a |

Searched for: `static`, `OnceLock`, `LazyLock`, `lazy_static`, `thread_local`,
`Once`, `set_var`, `remove_var`, `set_current_dir`, `env::var`, `vars`. No
`OnceLock`, `LazyLock`, `thread_local`, `set_var` or `set_current_dir` outside
`hygiene.rs`. No test needed its own binary.

## Decisions

- One process-wide scrub before `main`, not only `Command::env_remove` in the test
  helpers: the failing tests run git through autobahn-client's own
  `Repo`, which inherits the test process's environment. `env_remove` in the
  helpers alone left 15 tests failing. The start-up hook is a hand-written
  `.init_array` / `__mod_init_func` entry, so no new dependency; `remove_var`
  is only sound while the process has one thread.
- The sandbox replaces the real `HOME`. Tests passed with no global git
  config, so none relied on one.
- Real-repository checks look only for things that name the sandbox
  (worktree paths, config lines). Comparing the whole worktree list or job
  records would fail whenever another autobahn job changes that repository
  during a run, which happens in this repository.
- Simulator seeds: CI sets `SIM_SEEDS=50` (`.rack-ci.toml`); the default stays
  200. On a 16-core Mac, `cargo test -p autobahn-server --test sim default_seeds`
  finished in 6.1 s at 50 seeds, 13.2 s at 100 and 15.1 s at 200 (one run each).
  The 110 s on rack-ci at 200 seeds is from the AB-45 task body. Before CI
  ran, the 25 to 30 s expected at 50 seeds was inferred from these Mac runs.
  Measured on rack-ci at 49445ed (pi target, `SIM_SEEDS=50`), the `sim`
  binary finished in 26.60 s, nearly all of it `default_seeds` (one run, same
  experiment as above).

## Review findings

The first worker attempt was rejected with these defects; the second attempt
fixed them and the review of that attempt reproduced each fix on macOS.

- The sandbox path was matched as a plain substring, and the sandbox was
  named only by pid, so a run with pid 91122 matched another run's
  `autobahn-test-911220` and killed its processes. Fixed by a random suffix
  and `mentions` in `test-support/hygiene.rs`; reproduced as fixed with a
  detached process naming `<root>abc/x`, which the check left alone.
- A detached child that does not name the sandbox was not found. Fixed on
  Linux by the subreaper; still a limitation on macOS (module doc).
- An exited, unwaited child (a zombie) failed the run. Zombies are skipped.
- The worktree probe used the real repository and the check ran `git
  worktree prune` there, which drops every stale registration of that
  repository. The probe now uses a scratch repository (`HYGIENE_REPO`) and the
  check runs `git worktree remove --force` on sandbox paths only; a stale
  registration outside the sandbox survived the check in a scratch repository.
- The probe ignored `git worktree add`'s exit status. It now asserts it.
- Doc errors (`GIT_CONFIG_NOSYSTEM` excludes the system config, not the
  global one; an unsupported explanation of the simulator timings). Fixed.

The review of the second attempt found that a failed `ps` made the process
check pass with nothing checked; the check now reports it. The pre-merge
review found that the subreaper would make two dispatch tests fail on Linux
(the zombie entry above), that the `child` probe passed even with the
command-line match disabled because it also spawned a direct child (split
into `child` and `named`; with the match disabled, `named` fails on macOS),
that the sandbox directory was removed and re-created rather than created
exclusively (now `create_dir`), and several doc errors in `hygiene.rs`.

## Ruled out

- Stripping `GIT_CONFIG_*` in `git.rs` for production: it would ignore
  config the user passes on purpose.
- Comparing the real repository's `git status` before and after: a person or
  another job editing files during the run causes false failures. Writes to
  the real working tree are therefore not detected. Reopen if a test is found
  writing there.
- A per-test (rather than per-binary) leftover check: the exit check names
  the leaked paths but not the test. Reopen if the paths do not identify the
  culprit in practice.

## Left to do

- Windows is not supported by `hygiene.rs` (Unix only, like the tests).
