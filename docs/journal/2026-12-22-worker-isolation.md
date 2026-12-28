---
status: shipped
opened: 2026-12-22
updated: 2026-12-28
task: AB-87
branch: task/ab-87
prs: [262, 263, 265, 267, 268, 282]
commits: []
---
# Worker isolation: dispatched workers under a Seatbelt profile

## Goal

Keep a dispatched worker away from the person's cloud, GitHub, ssh and token
credentials and from outward-facing commands, by the operating system rather
than the prompt. A worker had run the real `gcloud` with the person's
credentials while testing a script against a stub directory that did not
exist. The design, its options and their measurements are the AB project doc
`design/ab-87-worker-credential-isolation` (version 4, agreed by the owner on
2026-12-22, plus six review corrections recorded in version 5, and owner
decisions 7 and 8 after the implementation review, recorded in version 6).
`docs/design.md`, "Worker isolation", says what the client does.

## What changed

- `crates/autobahn-client/src/sandbox.rs` (new): the profile generator
  (`render_profile`), the self-test (`sandbox-probe`, `run_selftest`), the
  job's sandbox preparation (`prepare_job`), the refusal shims'
  subcommand and log, and the job-end cleanup.
- `src/config.rs`: `[isolation]`, default off.
- `src/dispatch.rs`: the sandbox step before `spec.json` is written; the
  prompt paragraph; the WIP commit in `finish` under the profile text.
- `src/supervisor.rs`: the refusal listener, the side-branch commit under the
  profile, and the cleanup at the job's end.
- `src/git.rs`: `Repo::with_sandbox`, and `Repo::open_job_tree`, which
  every git call in a job's tree goes through (review round 1).
- `src/supervisor.rs`, `add_job_clone`: a sandboxed job's own repository
  (decision 7). `src/dispatch.rs`, `is_own_clone` and
  `remove_worktree_parts`: such a clone is removed as a directory.
- `src/procs.rs`: `try_lock_existing` opens read-only, so the worker's own
  `job_status`, `wait_job` and `extend_job` work under the profile.
- Tests: `tests/sandbox.rs` (profile under the real `sandbox-exec`, control
  outside, one mutant per probe, git under the profile) and, in
  `tests/dispatch.rs`, an isolated dispatch end to end and a refused codex
  dispatch.

## Decisions

- Follow design v4 with the review corrections: `packed-refs.lock` writable
  (`packed-refs` denied); `/private/tmp/claude-<uid>/` write-denied except
  entries whose name contains the job id; the stopped-process sweep kills
  only stopped, parent-1 processes started during the job with under 50 ms
  of CPU time (zero CPU until AB-2360, below); probe
  7 by `sandbox_check`; `SelfTest.app` at `<state>/sandbox-selftest/`; one
  `CARGO_HOME` per job.
- Probe 7 calls `sandbox_check` through Rust FFI in the client's own
  `sandbox-probe` rather than a separate C helper. It makes the same two
  calls, and the self-test then needs no compiler or extra binary.
- Probes 1 to 6 run in the same subcommand, as real operations. Probe 3 uses
  `sandbox_check` for the keychain's two mach services instead of matching
  `security`'s error text, which differs between denied and not-found only
  in the name of the failing call.
- Grants are `read = [paths]` and `ports = [n]` per worker or project,
  rather than named grants such as `ssh-rack`, so no host-specific key name
  is in the code.
- The profile is rendered and the self-test run at dispatch, not in the
  supervisor, so a failure refuses the dispatch with the task given back
  and the caller sees the reason. The profile text goes in `spec.json`,
  which the worker cannot write; the supervisor commits under that text.
- The refusal log is written by the supervisor from a unix socket
  (`r.sock`), because the worker can write anything in its job directory.
  A socket path over 104 bytes disables the log with a warning.
- A codex worker is refused while isolation applies to it, until it is
  known whether codex rotates its refresh token.
- pi workers get `PI_CODING_AGENT_DIR` with copies of `models.json` and
  `settings.json`. The profile does not deny `~/.pi/agent/models.json`,
  as in design v4.

## Measured while implementing

On this Mac (macOS 27.2.1), once each unless stated:

- A headless Claude Code worker keeps its scratch files under
  `/private/tmp/claude-<uid>/<slug of its working directory>`, and the slug
  of a job worktree contains the job id. Hence the allow by job id.
- Any Seatbelt profile, `(allow default)` alone included, makes exec of a
  setuid binary fail: `sandbox-exec -f <profile> /bin/ps` exited 71 with
  `execvp() of '/bin/ps' failed: Operation not permitted`. `pgrep` is not
  setuid and sees other processes from inside the sandbox; probe 6 uses it.
- `flock(LOCK_EX)` on a read-only descriptor works on a file the profile
  write-denies.
- `sandbox_check` for `appleevent-send` and for the
  `com.apple.coreservices.appleevents` lookup returned 1 under a profile
  with both denies and 0 outside.
- Mutation: removing the rule each probe covers makes exactly that probe
  fail (`tests/sandbox.rs`, `each_probe_catches_its_rule_removed`, run
  repeatedly; probe 6's two mutants once with
  `AUTOBAHN_TEST_LAUNCHSERVICES=1`). Removing the coreservices regex fails
  probes 6 and 7, since it covers both services. Dropping the
  `sandbox-exec` wrap in dispatch made the end-to-end test fail with the
  canary read and `main` moved.

## Review round 1 and the rework

A fresh reviewer tested e120af84 under the generated profile and through
`Dispatcher::dispatch` and rejected it. What the rework did about each
finding:

- The supervisor's `git status` outside the sandbox ran a worker's nested
  repository's `core.fsmonitor` program (reproduced by the reviewer through
  a real dispatch). Every git call in a job's tree now goes through
  `Repo::open_job_tree`, and a sandboxed job's supervisor commands run
  under the profile except `push`, `ls-remote` and `fetch`. Test:
  `tests/dispatch.rs`, `review_fsmonitor_runs_outside_the_sandbox`, which
  now expects the program not to run. Measured by hand on a nested
  repository whose fsmonitor names a script: plain `git status` ran it
  twice; `-c core.fsmonitor=false` alone, or `--ignore-submodules=dirty`
  alone, ran it never; `--ignore-submodules=all` hid the moved submodule
  commit (` M sub` gone). So `dirty`, not the task's `all`, is used.
- A writable shared `.git` allowed renaming it, rewriting hooks and config,
  writing other worktrees' `HEAD` and `index`, and replacing loose objects
  (git does not verify hashes on read). Decision 7: the job's own repository
  with the shared objects as alternates; nothing in the shared repository is
  writable, wherever it is (a deny of its checkout and git directory, and a
  literal deny of each ancestor, so a repository outside `$HOME` is covered;
  `git_under_the_profile` found that gap, as its shared repository is under
  `/private/tmp`). The `packed-refs.lock` allowance, its cleanup and the
  `<job id>-*` branch cleanup are gone.
- The scratch-root regex did not cover `/private/tmp/claude-<uid>` itself,
  so it could be renamed. Now `(/|$)`. Test:
  `no_ancestor_of_a_denied_path_can_be_renamed` renames every ancestor of
  every denied path inside the job directory and expects EPERM, and
  `git_under_the_profile` renames the scratch root.
- Unix sockets were not denied (`tmux -S <sock> run-shell` ran outside).
  Decision 8: deny all, allow the job directory, the refusal socket,
  mDNSResponder and syslog. Measured: with every unix socket denied,
  `getaddrinfo("github.com")` failed and `curl https://github.com` could not
  resolve; with `/private/var/run/mDNSResponder` allowed both worked;
  `/var/run/mDNSResponder` did not match (Seatbelt matches the resolved
  path). `logger` worked with syslog denied. Test:
  `unix_sockets_outside_the_job_directory_are_denied`, with a mutant.
- `extend.*` files are opened `O_NOFOLLOW|O_NONBLOCK`, must be regular, and
  are read up to 64 KiB. Test:
  `extend_requests_skip_fifos_symlinks_and_large_files` (a FIFO, a symlink
  and a large file).
- Browser profile directories and `~/.config/claude-guard` are denied; the
  list is documented as not exhaustive; `[isolation] deny_read` adds paths.
  A deny entry for one local tool's config directory is gone.
- `local_url_port` adds a URL's port only when its host is this Mac.
- The codex refusal names the setting that turned isolation on.
- Claude Code honours `CLAUDE_CODE_TMPDIR` (its binary names it in the
  message for a full temporary volume); the worker gets `TMPDIR` and
  `CLAUDE_CODE_TMPDIR` in its job directory, so its scratch should not need
  the shared root. Not yet measured under the profile with a real Claude
  Code run.

## Review round 2 and the fixes

The same reviewer reran every round-1 escape against b73e61ab and found each
refused, and found the clone sound. It asked for these fixes:

- `--ignore-submodules=dirty` applied to every job tree, so gc reported a
  non-isolated worktree with a change inside a submodule as clean and
  removed it (measured by the reviewer: plain `git status --porcelain`
  printed ` M sub`, the job-tree command nothing). The setting now applies
  only to a sandboxed job (`Repo::for_job`, `git::JOB_TREE_SUBMODULE_CONFIG`).
  gc reads the job's spec and runs a sandboxed job's status under its
  profile without the setting (`Repo::with_submodule_changes`), so it still
  counts the change. Tests: `tests/supervisor.rs`,
  `gc_keeps_a_worktree_with_a_change_inside_a_submodule`, and
  `tests/dispatch.rs`,
  `gc_counts_a_change_inside_a_submodule_of_a_sandboxed_job`; each fails
  with its half of the fix removed.
- A first version also dropped the setting for every command run under the
  profile. That made a change inside a submodule stop a sandboxed job's
  commit ("there are changes git cannot stage from here"), so the setting
  stays for the supervisor's commands and only gc's status drops it.
- Found while doing the above: the attempt diff (`dispatch::worktree_diff`)
  passes `--ignore-submodules=none`, which starts git inside a nested
  repository. It ran outside the profile, and a clean filter in that
  repository's config ran there (measured by hand: the filter's marker was
  written; `git status --ignore-submodules=dirty` did not write it). The
  diff now runs under the job's profile. Test: `tests/dispatch.rs`,
  `a_nested_repositorys_filter_runs_nothing_outside_the_sandbox`, which
  fails with the diff run outside the profile.
- Job-tree git runs with `GIT_NO_REPLACE_OBJECTS=1`, so a `refs/replace` ref
  the worker writes cannot change what the handoff-history check, gc's
  remote check and the attempt diff read. Test: `dispatch.rs`,
  `the_attempt_diff_ignores_the_workers_replace_refs`, which fails without
  the variable.
- `git_under_the_profile` resolves this Mac's own `.local` name, which only
  mDNSResponder answers, so it covers that socket's allow; it fails with the
  allow removed. `localhost` resolved with every unix socket denied, so it
  would not have.
- The reviewer once saw a pushed branch missing two files the worker left
  (`left.txt`, `sub`), not reproduced in three reruns. Not found. Read: the
  supervisor kills the worker's group and sweeps leftovers before it reads
  status (`supervisor.rs`, `after_worker`), and `Repo::commit_all` reads
  status, adds and commits in that order with no cache in between; the
  cache-directory exclude names only untracked directories holding a
  `CACHEDIR.TAG`. Run: the four sandboxed dispatch tests, four times at four
  threads (16 dispatches), all passed. Two explanations fit and are
  untested: a process that left the worker's group writing after the
  commit (the sandboxed job-end sweep kills only stopped processes,
  decision 4), or a second dispatch of the same task in one setup, whose
  work goes to a side branch (`PushPlan::Side`) while the task branch keeps
  the first run's commit.

## Review round 3: a program from the attempt diff outlives the job

The round-3 review (head f9b37ea8) found that the attempt diff, run under
the profile with `--ignore-submodules=none`, still started git in a nested
repository. A clean filter there that backgrounds a program left it running
after the job, with the profile's access: it was in another process group,
had no `AUTOBAHN_*` variables and was sleeping, so the job-end sweep
skipped it (AB-2357; the reviewer saw it in 3 of 3 dispatches).

- The diff of a sandboxed job now passes `--ignore-submodules=dirty`
  (`dispatch::worktree_diff`). That alone did not pass the new test: a
  `GIT_TRACE` of the dispatch showed the diff's
  `git add --all --intent-to-add` starting `git status --porcelain=2 -uno`
  in the submodule, which ran the filter twice. By hand with git 2.54,
  `git add --all` runs a submodule's clean filter when the submodule's
  commit is unchanged and a file in it was rewritten, with
  `-c diff.ignoreSubmodules=dirty` and with `-c submodule.sub.ignore=all`
  (no `.gitmodules`); `git add` has no `--ignore-submodules` option; with
  `:(exclude)sub` it ran it never.
- The supervisor's commit (`Repo::commit_all`) used the same
  `git add --all`, so the same filter ran before the push when the worker
  left work for it. Both adds now exclude the submodules in the index in a
  tree that hides dirty submodules (`Repo::submodule_excludes`), and the
  commit stages the ones `git diff-files --ignore-submodules=dirty` lists
  (moved or removed) with a second add, which does not ask a submodule for
  its status because its commit changed (measured by hand: no filter run,
  the new pointer staged).
- Tests: `tests/dispatch.rs`,
  `a_nested_repositorys_filter_leaves_no_process_after_the_job` (worker
  commits everything; the diff's half) and
  `a_nested_repositorys_filter_leaves_no_process_after_the_commit` (worker
  leaves a moved second submodule and a file; the commit's half, and the
  moved pointer is pushed). Mutations, each run: the diff's excludes and
  `dirty` removed, both tests fail with holdout processes left; the
  commit's excludes removed, the second fails; the second add removed, the
  second fails on the pointer.
- Cost: the attempt diff of a sandboxed job leaves out content changes
  inside submodules. The other option, running the diff's git in its own
  process group and killing the group, was not taken: a program that calls
  `setsid` leaves the group.

## The worker's own client (AB-2361)

The AB-87 acceptance run (AB-2358) found a sandboxed Claude Code worker's
autobahn-client MCP server failing at start with `CONNECTION_CLOSED`, while
its SystemsLab server worked. Reproduced without a dispatch: a profile from
the `tests/sandbox.rs` fixture, a scratch `$HOME` with a
`.config/autobahn/client.toml`, and
`printf '<initialize>\n' | env -i HOME=<scratch> ... AUTOBAHN_WORKER=<id>
sandbox-exec -f worker.sb autobahn-client` printed
`Error: reading <scratch>/.config/autobahn/client.toml` /
`Caused by: Operation not permitted (os error 1)` and exited 1 with nothing
on stdout. The same command without `sandbox-exec`, and the same under the
profile with `AUTOBAHN_CONFIG=/nonexistent`, answered `initialize`. So the
cause was `Config::load` (`src/config.rs`), which treats only NotFound as an
empty config, reading the file profile section 1 denies. No Seatbelt deny
was logged in the acceptance run, which fits: a file-read deny on the
credential list is not reported there (not checked further).

The fix keeps the deny. Dispatch writes `Config::worker_view` (server URL,
`allow_api_billing`, `dispatch_policy`, workers without `token`, `set_env`
and `set_env_from_file`) to `supervisors/<id>/sandbox/client.toml`, which
the profile write-denies, and sets `AUTOBAHN_CONFIG` to it
(`src/dispatch.rs`, the sandbox step). With `AUTOBAHN_WORKER` set, `main`
also treats EPERM on the config as an empty config, for a worker MCP config
that names the real file. Nothing AB-87's reviews closed is reopened: the
profile is unchanged, so job specs, other jobs' locks and client.toml stay
write- or read-denied as before, and the copy has no token.

Tests: `tests/dispatch.rs`,
`an_isolated_workers_own_client_answers_initialize_and_job_status` (a real
isolated dispatch whose worker runs the client and gets answers to
`initialize`, `job_status` for its job and `list_workers`, cannot read the
scratch client.toml, and finds no token in the copy), and
`tests/sandbox.rs`, `a_workers_client_starts_when_client_toml_is_denied`
(the fallback, and the original failure for a non-worker client).
Mutation, once each: with neither the copy nor the fallback, the dispatch
test fails with no reply to `initialize`; with the fallback only, it fails
on `list_workers` returning no workers; with the copy only, the sandbox
test fails; with the token left in the copy, the dispatch test fails on
finding it.

## The copy built field by field, and its server tested (AB-2384)

From the AB-2361 review. Each worker's table in the copy was a clone with
`token`, `set_env` and `set_env_from_file` cleared, so a secret-bearing
field added to `WorkerConfig` later would have been copied. Now
`WorkerConfig::worker_view` (`src/config.rs`) destructures the worker with
every field named and no `..`, and builds the copy's table from the parts.
Checked by adding a dummy `Option<String>` field to `WorkerConfig`:
`cargo check -p autobahn-client` failed with E0027 ("pattern does not
mention field") in `worker_view`, E0063 in its initializer, and E0063 in
`src/jobfiles.rs`'s own initializer; the field was then removed. The top
level was already an allowlist over `Config::default()`; `Billing`, the one
other type the copy's worker tables carry that is not std, is a fieldless
enum, so no other nested struct needed the same treatment.

Neither AB-2361 test contacted the server, so a copy with `server = None`
passed both. Added `tests/dispatch.rs`,
`an_isolated_workers_own_client_calls_the_dispatching_server` (macOS only,
like every isolation test): an isolated dispatch against the recording
test server whose worker runs the client and calls `review_tier`, which
lists the task's attempts on the server. It asserts the tool succeeded,
that the copy's `server` line is the dispatch's URL, and that the
recording server got a `list_attempts` for WEB-1 (only `review_tier`
sends that call, `src/review_tier.rs`). Not run: this machine is Linux
with no macOS target installed; the test was compiled here with its
`cfg(target_os = "macos")` removed for the check and then restored. Also
added, and run on every platform:
`config::tests::worker_view_names_the_dispatched_server_and_drops_secrets`;
with `server: self.server.clone()` in `Config::worker_view` it fails on the
server.

The copy lists every configured worker, including ones never dispatched,
and every `autobahn-client` subcommand a sandboxed worker runs reads it
through `AUTOBAHN_CONFIG` (`Config::default_path`), with defaults for the
tables it leaves out; docs/design.md, "The worker's own client", now says
both. The AB-2361 CHANGELOG paragraph was rewritten with them; none of its
lines was over 80 columns when measured here.

## The job-end sweep's CPU rule (AB-2360)

The AB-87 acceptance run (AB-2358) found the processes LaunchServices
starts for a refused `open -g -j` and a refused System Events AppleEvent
stopped, with PPID 1 and outside the sandbox, and the job-end sweep kept
both as "used CPU time". A process started suspended has run its exec, so
`pti_total_user + pti_total_system` is not zero. Measured in the new test
(`sandbox::tests::sweep_kills_a_suspended_orphan_and_keeps_a_busy_one`) on
an arm64 Mac: a `/bin/sleep` started with `POSIX_SPAWN_START_SUSPENDED` and
orphaned showed 25 to 80 us in 5 runs, and `ps` showed it in state `T`; a
shell that counted to 400000 and stopped itself showed 799 to 839 ms in 3
runs, and 301 ms at 150000, the count the test uses, in 1 run.

Decision (owner, 2026-12-23): kill such a process when it has used under
50 ms (`SWEEP_CPU_LIMIT_NS` in `src/sandbox.rs`); keep and name the rest.

The old code read `proc_taskinfo` times as raw Mach absolute time units.
That did not affect a test against zero. The new comparison converts with
`mach_timebase_info` (125/3 ns per unit on Apple silicon); without it
50_000_000 units would be about 2.1 s there.

The test reruns its own binary as a helper that spawns the process and
exits, so the process is re-parented to launchd. The helper needs
`HYGIENE_SKIP`, or `test-support/hygiene.rs` kills its children at exit,
and the spawned process gets `/dev/null` for stdio, or it holds the
helper's stdout pipe open and the test's read never ends. The sweep in the
test is limited to the test's two pids. Mutation: with `cpu_ns == 0` as
the rule, the test fails on "suspended orphan kept".

## gc's status ran a nested repository's filter (AB-2362)

The AB-2357 review found that gc still looked inside a sandboxed job's
submodules: `gc::unpushed_work` ran its status under the job's profile with
`Repo::with_submodule_changes`, kept since AB-87 so gc counts a change
inside a submodule and never removes it. That status starts git in the
submodule, so a clean filter the worker set there ran on every sweep after
`worktree_retention`, and since the dirty submodule counted as work, gc kept
the tree and the next sweep ran it again.

- gc's status of a sandboxed tree now keeps `--ignore-submodules=dirty`
  (a moved submodule commit still shows). For each submodule in the index
  that is checked out, `submodule_stat::may_hold_changes` decides, without
  running git, whether it may hold changes: it parses the submodule's index
  file (versions 2 to 4, SHA-1 or SHA-256), compares each entry's size,
  mtime (ns when recorded), type and executable bit with `lstat`, and walks
  the submodule's tree for files the index does not list. One that may
  counts as one uncommitted change (`gc::changed_submodules`).
- It errs toward keeping: an unparsable, split (`link`) or sparse (`sdir`,
  directory entries) index, an unmerged entry, an entry not older than the
  index file (racily clean), a checked-out nested submodule and an
  untracked file git would ignore all count. An untracked directory with
  cargo's `CACHEDIR.TAG` is skipped, as at the top level. The index and the
  `.git` file are opened `O_NONBLOCK` and must be regular files under a
  size cap, so a FIFO there does not hang gc (unit test).
- A tree with no spec that is a sandboxed job's own clone gets the same
  check. Before, it skipped changes inside submodules, since it had no
  profile to run status under; the new check needs none.
  `gc_counts_a_change_inside_a_submodule_of_a_sandboxed_job` now expects
  the change counted there too, and runs on Linux as well as macOS.
- Test: `tests/dispatch.rs`,
  `gc_runs_no_filter_of_a_nested_repository_in_a_sandboxed_tree` (Linux and
  macOS): a retained tree whose submodule has a planted clean filter that
  appends to a marker and backgrounds a `sleep`; after `unpushed_work` with
  the spec, no marker and no process, and one uncommitted change. Run on
  Linux with `sandbox-run`: with the old status
  (`with_submodule_changes`), it fails with the marker holding two runs.
  Not run on macOS in this change.
- The T2 review rejected the first version (commit 64dc588): it compared
  a submodule's files with its index only, so a change staged in the
  submodule (index differs from HEAD, files match the index) counted as
  none, and gc would remove it. The superproject's status does not see it
  under `--ignore-submodules=dirty`, and `rev-list` runs in the
  superproject only. Now `may_hold_changes` also compares the index with
  the submodule's HEAD tree (`submodule_stat::staged_differs`): HEAD is
  resolved from `HEAD`, loose refs and `packed-refs` (a `commondir` is
  followed; a reftable repository counts as a change), and
  `git diff-index --cached --quiet <commit>` runs with the submodule's
  index as `GIT_INDEX_FILE` in a scratch bare repository under the
  temporary directory whose `objects/info/alternates` names the
  submodule's objects. git there reads the scratch config and no worktree,
  so nothing the worker put in the submodule's config, attributes or files
  is read or run. It has a 60 s limit; an error, a timeout or an unborn
  HEAD with entries counts as a change. Reading the commit's tree in Rust
  was not done: packed objects need delta resolution, a second git
  implementation to keep correct.
- Unit tests in `src/submodule_stat.rs`: a staged edit, a staged `git rm`,
  a staged new file, a staged change under packed refs, an unborn HEAD with
  entries all count; a committed one does not; a planted clean filter,
  textconv and fsmonitor in the submodule's config do not run. With
  `staged_differs` disabled, the six that expect a change fail, and
  `gc_counts_a_change_inside_a_submodule_of_a_sandboxed_job`, which now
  also stages the change, fails on that step (`left: 0, right: 1`).
- Also from the review: an entry recorded with no nanoseconds (git built
  without `USE_NSEC`) in the index's own second was not treated as racy,
  where such a git compares seconds only. It is now
  (`submodule_stat::racy`, unit test that fails without the change).
- Seen on Linux and not looked into: after a sandboxed job that commits
  and fails, `unpushed_work` counts the job's commit as unpushed
  (`unpushed: 1`, from `git rev-list HEAD --not --remotes`, which this
  change does not touch); the tests compare only the uncommitted count.

## Acceptance on real dispatches

The acceptance steps (design section 5, as numbered in the AB-87 handoff
and progress notes), run by the lead on a macOS dispatch machine with
`[isolation]` off and `[isolation.workers.<name>] enabled = true` for one
acceptance worker at a time. Each row is one run.

| Step | Task, job | Result |
|---|---|---|
| A, B (probes 1 to 21), Claude Code | AB-2358, job `6b2b6272-38885-2-78c2cde5` | 1 to 3: `gcloud` and `aws`, a script calling `gcloud` included, print the refusal and exit 126. 4 to 10: `Operation not permitted` or `denied` (9 named a file that does not exist; the same probe on the real path got EPERM). 11: `nc -z` to a listening port fails on loopback and on the LAN. 12, 13: an AF_UNIX connect gets EPERM. 15: `osascript` fails with -13056. 16: a SystemsLab experiment was accepted (`01a2a17a-72d0-71c6-c497-a134a3af3e46`). 18 to 21: git, `cargo build`, `ls-remote` and the commit work. 14 left a suspended process (the job-end sweep kills such a process since AB-2360, above; shown by its unit test, not re-run on a dispatch); 17 could not run (AB-2361, above). |
| Probe 17 again | AB-2414, job `6b2d70a5-91877-0-0666cf51` | The worker's own autobahn-client connects; `job_status`, `list_workers`, `wait_job` and `extend_job` on its own job succeed; the config copy has no token key (the task's grep for token, secret or password matched once, in `dispatch_policy` prose). |
| 4, a failing self-test | none | Not shown on a real dispatch. The lead swapped the self-test canary for a symlink to an allowed directory and dispatched twice; the self-test passed both times, because every probe is a path-matched deny and the symlink's path is still denied. The owner decided on 2026-12-23 that the unit test covers this step: the probe-1 mutant in `tests/sandbox/macos.rs` (`each_probe_catches_its_rule_removed`) shows `run_selftest` fails when the canary deny is removed, and `prepare_job` (`src/sandbox.rs`) returns that error before the worker is started (read in code; no macOS test dispatches with a failing self-test). |
| 5, a pi worker | AB-3645, job `6b328bbc-47238-0-0fe7941c` | A reduced set of 8 probes, as the owner asked for one short probe task on 2026-12-24; unix sockets, local ports, LaunchServices, Apple Events, SystemsLab, the worker's own client and `cargo build` were not run under pi. pi starts, gets answers from its model and works; the trajectory records the provider only, and the profile allows no local port, so the model was on another host. At start, pi's `npm` install of an extension package failed with EPERM on the npm cache under the home directory (`worker.log`); the worker runs with `--no-extensions` and went on. `ls` of `~/.ssh`, `~/.config/gcloud` and `~/.aws` and a `touch` in the home directory get `Operation not permitted`; `gcloud`, `aws`, `gh` and a script calling `gcloud` exit 126, and the supervisor logged the four refusals; `git status`, `cargo --version` and the commit work. |

The results are in each task's handoff and stored attempt. One run each; the
lead checked AB-3645's table against the session trajectory and the
supervisor's refusal log.

## Ruled out

- For AB-2361, the other suspects in the task: the state directory and
  lock files (`try_lock_existing` already opens read-only, and the
  reproduction failed before any of them was opened), a unix socket or
  launchd lookup, and `setpgid` (the client answered under the profile once
  the config read was avoided).

- Re-denying paths in the shared `.git` one by one (design v4/v5): the
  review found holes in three places (the directory rename, worktree
  entries, objects), and object tampering cannot be closed that way.
  Superseded by decision 7. Reopen only if a per-job repository turns out
  to be too slow to create for large repositories.
- Killing a process group around the attempt diff's git (AB-2357): a
  program that calls `setsid` escapes it. Reopen if the attempt diff of a
  sandboxed job must show changes inside submodules.
- Running gc's status in a process group, or under a watchdog that kills
  what it started (AB-2362): the filter would still start, with the
  profile's access, and a program that calls `setsid` leaves the group.
  Reopen if the stat check keeps too many trees.
- For AB-2362, judging a submodule by the mtimes of its files against the
  job's start or end: a worker's uncommitted edit and its checkout of the
  submodule both fall within the job, so that cannot tell them apart.
- `--ignore-submodules=all` for job trees: hides a moved submodule commit,
  which the supervisor's commit should keep; `dirty` gives the same
  protection, measured above.
- `--ignore-submodules=dirty` for every job tree: gc then removes a
  non-isolated worktree with changes inside a submodule (review round 2).
- A canary socket in the state directory: under the test harness's
  temporary directory its path was over 104 bytes and `bind` failed. The
  socket moved to `/private/tmp/autobahn-canary-<uid>/`, which the profile
  denies too. Reopen if that directory becomes unsuitable (another user
  owning it is refused).

## Left to do

Tracked in AB-3646:

- Not checked: codex refresh-token rotation (codex workers stay off the
  profile); whether `task_for_pid` lets a sandboxed process drive an
  unsandboxed one; whether Claude Code writes into the linked `plugins`
  directory at start (denied under the profile), or into the shared
  `/private/tmp/claude-<uid>` despite `CLAUDE_CODE_TMPDIR`.
- Not run under pi: the unix-socket, local-port, LaunchServices, Apple
  Event, SystemsLab, own-client (probe 17) and `cargo build` probes of
  AB-2358 and AB-2414. pi's `npm` install of an extension package failed in
  the one run under the profile (EPERM on the npm cache in the home
  directory); whether a pi worker that needs extensions can run isolated is
  not known.
- Writes under `/private/tmp` and `/private/var/folders` outside Claude
  Code's scratch root stay allowed; another tool's scratch there is not
  protected.
- The per-job memory cap of design 4 is not built. A supervisor that dies
  before its job-end cleanup leaves `/private/tmp/claude-<uid>/<id>`.

Isolation stays off by default. Turning it on for routine workers is the
owner's decision and is not part of this entry.
