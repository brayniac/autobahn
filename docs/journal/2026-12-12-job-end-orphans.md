---
status: shipped
opened: 2026-12-12
updated: 2026-12-12
task: AB-186
branch: task/ab-186
prs: []
---

# End the processes a worker orphaned outside its process group

## Goal

On 2026-12-12 a Mac had 95 `bash` processes running
`host-setup/anvil-resident/resident-token-push` from three job worktrees, all
with parent pid 1 and each in a process group other than its worker's. A test
script in brayniac/infra started each one with `push_env <script> &`, where
`push_env` is a shell function, and then killed `$!`, the subshell; the
script was reparented to init mid-job. The job-end kill of the worker's group
and the walk of its descendants ([2026-12-11-stop-tool-calls.md](2026-12-11-stop-tool-calls.md))
both run after that, so neither saw them. They kept gc's rule 3 from
removing two finished jobs' directories. The goal: at a job's end, end every
process the worker started, report them in the job's warnings, and touch no
process outside the job.

## What shipped

- `crates/autobahn-client/src/procs.rs`: `scan_job_processes(job_id,
  job_dir, worker_start)` reads the process table and signals nothing. A
  process is the job's by rule 1, the whole environment entry
  `AUTOBAHN_WORKER=<id>`, or by rule 2: an empty or unreadable environment,
  working directory or executable in the job directory (path comparison),
  started at or after the worker (`StartTime::at_or_after`), no controlling
  terminal (`has_tty`), and a nearest ancestor with a readable, non-empty
  environment, if there is one below pid 1, that has the job's entry
  (`no_other_jobs_ancestor`). `sweep_job_processes`
  kills what each scan finds in rounds and takes a `scope`; with one, a pid
  is signalled only if its working directory, read again at the signal
  (`cwd_of`), is in it. Commits d414da0, 21f194f, cb16300.
- `crates/autobahn-client/src/supervisor.rs`: `sweep_leftovers` runs at the
  start of `after_worker`, in the stop path after the group kill, and in
  recovery; its result becomes warnings (`sweep_notes`). The debug-only
  `Hooks::sweep_scope` is passed as the scope.
- docs/design.md, "Ending a job's processes", and test rows 62 and 63.

## Decisions

- Rule 1 first: the supervisor sets the entry and every process the worker
  starts inherits it across `fork`, `exec`, `setsid` and reparenting.
- Rule 2 because on macOS `KERN_PROCARGS2` returns no environment for an
  Apple platform binary, and the leaked processes were `/bin/bash`. The
  working directory alone would take a shell the lead opened in the
  worktree. Each other condition keeps out one case, and a process kept out
  is reported so rule 3 still keeps the directory:
  - the start time, a shell opened before the worker started;
  - the terminal, an interactive shell in a terminal window;
  - the ancestor condition, a shell with no terminal opened after the
    worker by a process outside the job: the Bash tool shell of the lead's
    Claude Code session (`/bin/bash`, tty `??`, parent `claude`), an
    editor's shell, or a shell a worker running a supervisor of its own
    (this crate's tests do) starts in the inner job's directory.
- The ancestor walk stops at the first ancestor whose environment is
  readable and not empty, and returns whether it has the job's entry
  (9839b56). Until then it stopped only at an environment with an
  `AUTOBAHN_WORKER` entry and returned true at pid 1, so it walked past the
  lead's `claude` and took the lead's Bash tool shell in the worktree. The
  review of 4de2835 found and reproduced this with a scan-only test. A
  process the worker orphaned has pid 1, or a chain of platform binaries
  up to pid 1, above it, so the walk still finds no readable ancestor and
  passes it. Reopen if: a process outside the job is taken although its
  nearest readable ancestor is not the job's, or a worker's orphan is
  missed because an ancestor dropped the entry (design.md, "Not covered").
- Tests cannot signal outside their temporary directory. The unit test
  asserts on `scan_job_processes`; the sweeps the tests run have a `scope`
  in the test's temporary directory.

## What killed the first worker

The first worker on this task (job 6b1d04b9-38534-4-b1239b89) exited 143 at
08:37Z while running mutations. Its trajectory shows the last command ran,
after mutation A's tests, `ps -axo pid,command | grep -E "...|token-push" |
grep -v grep | awk '{print $1}' | xargs kill`. A Claude Code worker runs as
`claude -p ... <prompt>`, and the prompt, which names
`resident-token-push`, is in its arguments and does not contain "grep", so
the line sent SIGTERM to the worker itself. The sweep did not do it. Cleanup
in this branch kills only pids the test recorded.

## Ruled out

- Killing the worker's process group at the end: the processes were each in
  a group of their own. Reopen if: never; group membership is not inherited
  across `setpgid` or `setsid`.
- A continuous walk of descendants while the worker runs: a process started
  and orphaned between two polls is missed. Reopen if a platform without
  readable environments must be covered.
- `PR_SET_CHILD_SUBREAPER` or a cgroup: Linux-only, and the supervisors
  this was found on run on macOS. Reopen if supervisors run only on Linux.
- Matching by command line or name: it matches unrelated processes,
  including the worker itself (above).

## Verification

`cargo test -p autobahn-client --test supervisor -- the_job_end`: 2 passed
(macOS, cb16300). Mutations, each run once on macOS with the two tests
(script in the handoff):

| Mutation | `the_job_end_sweep_takes_only_the_jobs_processes` | `the_job_end_kills_what_the_worker_orphaned` |
| --- | --- | --- |
| Rule 2 off | fails | fails (one orphan survives; by the rules, the `/bin/sh` one) |
| Rule 1 off | fails | fails (one orphan survives; by the rules, the session sleeper) |
| No start-time check | fails | passes |
| No ancestor check | fails | passes |
| Entry matched as a prefix | fails | passes |
| Working directory as a string prefix | fails | passes |
| No sweep | passes | fails (both survive) |

After the runs no process from the tests was left (`ps`, by this job's
build path).

## A git config race found on the way

`cargo test --workspace` on 20aee31 failed in `max_jobs_queues_a_second_job`
with "started did not appear". The job's `error` (now printed by
`job_report`) was `git config branch.task/web-2.merge refs/heads/task/web-2
failed: error: could not lock config file .git/config: File exists`: two
jobs on one repository writing `.git/config` at once, one starting while
another ended, and git does not wait for `config.lock`. Counts of full
runs of `--test supervisor` on this Mac: branch 4 failures in 23 (all in
runs that took 46-54 s, against 32-33 s otherwise), main d35f149 0 in 8;
then interleaved main and branch, 0 in 7 each for this failure. Whether
the sweep raises the rate is not shown; the race is in code this branch
did not change (`supervisor::add_job_worktree` and the job-end
`git config --unset`). Fixed in `Repo::git`: a `git config` that failed on
the lock is run again every 20 ms for up to 5 s
(`a_config_write_waits_for_the_config_lock`, red with the retry removed).

The interleaved runs also failed
`the_job_end_kills_what_the_worker_orphaned` once: its gc check ran while
the finished supervisor still held its lock. It now uses
`sweep_now_unlocked`, as the other gc tests do.

`git config` now runs with `LC_ALL=C` (002a193), so the match on "could
not lock config file" does not depend on the locale. Not tested: the git
on this Mac (Apple Git-157) has no translations to switch to.

## Tests added after review

On 9839b56, macOS, each run once:

| Test | Red under |
| --- | --- |
| `the_job_end_scan_skips_a_shell_under_an_unmarked_readable_process` | the old walk (stop only at an `AUTOBAHN_WORKER` entry) |
| `the_job_end_scan_skips_a_shell_under_an_unmarked_process_under_a_shell` | the old walk |
| `the_job_end_scan_skips_a_process_with_a_terminal` (pty from `openpty`) | the terminal condition removed |

## Left to do

- A platform binary someone outside the job starts in the worktree with no
  terminal after the worker, that is then orphaned to pid 1, is taken
  (design.md, "Not covered").
- On Linux an `env -i` orphan reparented to a child subreaper whose
  environment is readable and has no entry, or another job's, is not taken
  (design.md, "Not covered").
