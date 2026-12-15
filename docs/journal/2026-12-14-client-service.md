---
status: shipped
opened: 2026-12-14
updated: 2026-12-14
task: AB-51
branch: task/ab-51
prs: [153]
---
# The client service: start-up work with no MCP session

Status: open. Designed in `docs/design.md`, "The client service (AB-51)"
(87f7266), revised for design review round 1 (990b0a5), implemented on
`task/ab-51` (9cd5c28, 6477c4b) with every test the section lists passing,
and fixed for implementation review rounds 2 and 3 (bb6c440), 4
(f7a7777) and 5 (eb68782). The owner chose the long-lived service on
2026-12-14. Not merged; whoever merges sets
`status: shipped` here and in the index.

## Goal

Recovery of a job whose supervisor died, the completion of pending records
(checkpoint records, `release.pending.json`, `attempt.pending.json`) and
the `[resume.projects]` re-dispatch of parked experiment tasks ran only in
a connected MCP client: at its start, on `job_status`, `wait_job` and
`dispatch`, and in its loops (`crates/autobahn-client/src/main.rs` before
9cd5c28). With no session open none of it runs. AB-51, as rescoped on
2026-12-14 after AB-52 (`2026-12-13-recovery-finishes-jobs.md`), asks for a
mode that runs it with no session, installed as a launchd agent or systemd
user unit.

## Prior work

`2026-12-11-experiment-resume-loop.md` ruled out "a LaunchAgent/systemd
installer with a token file", reopen condition "leads need resumes on a
machine where no session is connected for hours and the delay matters".
The owner's rescope of AB-51 asks for it, which is taken as meeting that
condition. The token-rotation cost that entry named remains: a rotated
token needs `service install` again.

The task body says a reboot on 2026-12-13 left jobs unrecovered for hours.
`2026-12-13-client-memory-growth.md` ("No job supervisor was killed")
records recovery marking those jobs 2 minutes after the reboot, because a
session started. The design states the cost of the gap without that
figure.

## Decisions

- A long-lived process, `autobahn-client service`
  (`crates/autobahn-client/src/service.rs`), that runs one pass at start and
  then every `--every` seconds (default 60), plus the `[resume.projects]`
  loop and the hourly sweep. A pass is the MCP client's start-up work, now
  one function, `service::pass`, which the MCP client also calls
  (`Mode::ClientStart`). Long-lived because the review-panel runner (AB-43)
  needs one; `--once` exists for a timer. The owner confirmed the
  long-lived form as the default on 2026-12-14 (AB-51 task body).
- One service per state directory, because each directory has its own
  client.toml, token and `CLAUDE_CONFIG_DIR`, and every lock is per
  directory.
- Configuration through a 0600 env file read by the binary, not the unit's
  environment, so the token is not in a plist and worker `env` and
  `token_env` variables reach dispatch and recovery
  (`Dispatcher::worker_env`, `WorkerConfig::resolve_token`).
- The service's finder leaves a job whose worker token does not resolve
  (`Dispatcher::recover_dead_jobs_with_tokens`), because a recovery without
  the token finishes the job with nothing pushed or uploaded (design review
  finding 3). Test
  `the_service_leaves_a_job_whose_worker_token_it_lacks`, seen red with
  the plain finder.
- A config the service cannot use is waited out; a change to the binary or
  env file exits 75 for launchd (`KeepAlive.SuccessfulExit = false`) or
  systemd (`Restart=on-failure`) to start it again (finding 5).
- Releases and uploads in a pass use the 10 s `RUNNING_RESUME_BUDGET`,
  including at start, since the service may start before the network.
- The plist sets `ProcessType Interactive` and 65536 open files; the
  systemd unit `KillMode=process` and `LimitNOFILE=65536` (findings 6 and
  the cgroup kill).
- A recovery's "the server did not respond to whoami" warning replaces the
  previous one, since the service starts a recovery every pass while the
  server is down (finding 11; `supervisor::replace_warning`).

## Ruled out

Recorded in the design section's "Ruled out", with reopen conditions: a
timer as the default, an RPC target for dispatch and status, the MCP
client deferring to the service, one service for several state
directories, a LaunchDaemon, and install loading the unit.

## Review findings

Design review round 1 (fresh agent, 13 findings, verdict "fix design
first"). Answered in 6477c4b and 990b0a5: the problem statement's evidence
(1), the timer alternative (2, ruled out as default, `--once` added), the
token-less finder (3), upgrade on macOS (4, kills restart under
`KeepAlive`; heartbeat file added; reporting a stopped service left out),
the restart loop on config errors (5), launchd resource defaults (6),
linger (7, stated, install prints it), the capture list (8, now
`BASE_ENV`, `RUST_LOG` only with `--env`, no `SSH_AUTH_SOCK`), the token in
shell history (9, `--token-stdin`), timing and log volume (10, figures
corrected, recovery first, stderr emptied past 16 MiB), warning growth
(11), the env-file format (12, specified), and text fixes (13).

Implementation review round 2 (fresh agent, 9 findings, verdict "fix
first"), answered in the commit after 0a71c52: `--once` waited forever on
a missing token or bad config, now exits 1 (1); the command line is parsed
before the env file, so `--help` and usage errors no longer wait on it (2);
the token-checking finder looks only at jobs whose lock is free and whose
phase and schema it knows, so a live job is not reported as left (3);
misplaced doc comments in supervisor.rs and dispatch.rs (4); the CHANGELOG
entry's intervals and its claim about duplicate uploads (5); `log_resume`
logs a waiting task at `info` (7); the watch is taken before the env file
is read (8); install matches the env file as a whole rendered argument
(9). Finding 6 (close the entry) waits for the merge.

Implementation review round 3 (the lead's fresh review of a31688a, verdict
"fix first"), answered in bb6c440:
- `service install --print` printed worker `token_env` and `env` values in
  clear. It now redacts `AUTOBAHN_TOKEN`, every worker's `token_env` and
  every value outside `BASE_ENV` and the fixed captured list
  (`service::secret_names`). Test `print_writes_nothing_and_redacts_secrets`,
  red with only `AUTOBAHN_TOKEN` redacted.
- `--once` ran the `[resume.projects]` pass when `[resume] interval_minutes
  = 0`. Test `service_once_leaves_resume_off_when_its_interval_is_0`, red
  with the guard removed (the check is the jobs directory: a dispatch
  leaves the task `blocked` until its supervisor claims it, so the first
  version of the test, which checked the task state, passed with the guard
  removed).
- A second service exited 0 on a held `service.lock`, which neither
  launchd nor systemd restarts, and took the lock after the token and
  config waits. The lock now comes first and a held lock is retried every
  interval. Test `a_second_service_waits_and_a_workers_service_exits`, red
  with the exit-0 branch restored.
- The module doc listed the pass out of order.
- On Linux `current_exe` resolves symlinks, so the unit and the binary
  watch named a versioned target. Both now use `argv[0]` when it is
  absolute (`service::own_path`). Test
  `the_service_exits_75_when_its_symlink_is_repointed`. Restoring
  `current_exe` in the watch did not turn it red on macOS, where
  `current_exe` returns the path the process was started with; the test
  was not run on Linux.

Design and implementation review round 4 (fresh agent on bc8e719, design
procedure for the design section and the code; verdict "fix first",
documentation only): the text said the lock came before every wait, but an
unreadable env file is waited out before it, since the env file sets the
state directory, and that wait slept 60 s rather than `--every` (fixed in
code and text); the `--print` text said every worker `env` value was
redacted, but a worker `env` name on the shown lists (`CLAUDE_CONFIG_DIR`,
the two URLs) is printed (text corrected; a URL with credentials in it is
printed); history phrasing in the design section; `--once` help and two
unwrapped lines. It found no functional defect in the code and checked the
coexistence table, budgets and Tests subsection against the code.
The fixes went in f7a7777. A fresh re-review of `bc8e719..f7a7777` gave
"merge", with text fixes applied in 1583ff2 (the variables `--print` shows
named, paragraphs rewrapped). Its one other finding, no test for the
env-file wait following `--every`, is deferred: the test interval override
(`AUTOBAHN_TEST_SERVICE_EVERY_MS`) applies to the old and new code alike,
so a test could not tell them apart without a wait of a minute or more.

Re-review of 569acfe (round 5, lead's reviewer; verdict "fix first",
attempt 01a27678): the round-3 fixes held, but two defects remained. First,
Install step 3 said a shell passes the path it found on `PATH`; bash passes
the name as typed, so `service install` run from a shell fell back to
`current_exe`, which on Linux names the symlink's resolved target. Second,
`parse_env_file` printed a line with no `=` whole, token included, and
under launchd that error lands in `service.log`. Fixed in eb68782:
`resolve_own_path` looks a bare `argv[0]` up on `PATH` and takes the first
hit with `current_exe`'s device and inode, by the path found; it joins a
relative path with a `/` to the current directory; and env-file errors name
the line number only. The other error and log sites in `service.rs` print
variable names, paths or `--print`'s redacted values, not values from the
env file. Four unit tests cover these, using a temp dir with a symlinked
binary and a `PATH` that names it, and each goes red when its fix is
reverted (identity check dropped, `PATH` search skipped, relative join
skipped, the line echoed again).

## Verification

`cargo test -p autobahn-client --test supervisor service` runs the nine
service tests; `cargo test -p autobahn-client --test service_install` the
six install tests. Mutations seen red: the pass without
`recover_dead_jobs` and the service without the resume loop fail the two
acceptance tests; the plain finder in place of the token-checking one
fails the token test; removing the finder's lock check fails it too (a
live job reported as left).

## Left to do

- `notices` reporting a stopped service (stale `service/heartbeat`) and an
  env file missing a variable the workers need.
- Loading the units on a real launchd and systemd; a worker's limits under
  launchd; linger.

## Open questions

None. The long-lived vs timer question was answered by the owner on
2026-12-14: long-lived.
