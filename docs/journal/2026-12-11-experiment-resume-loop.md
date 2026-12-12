---
status: shipped
opened: 2026-12-11
updated: 2026-12-11
task: AB-183
branch: task/ab-183
prs: []
---
# A running client resumes parked experiment tasks

## Goal

An experiment task parks `blocked` on its SystemsLab experiments, and
`autobahn-client resume` was meant to dispatch it again once they finish
([2026-12-08-experiment-tasks.md](2026-12-08-experiment-tasks.md)). Nothing
ran it on the lead's machine. From the task (AB-183), reported 2026-12-11:

- INFRA-121 stayed blocked after its experiments finished until a lead
  dispatched it by hand.
- INFRA-136 parked on one experiment that succeeded at about 22:46Z; it was
  still blocked at 23:30Z and was then dispatched by hand.
- `launchctl list` showed no LaunchAgent or cron entry for `resume`.
- `autobahn-client resume --dry-run --worker claude-opus INFRA` from a
  lead's shell exits with "resume: --token or AUTOBAHN_TOKEN is required".
  The MCP client gets `AUTOBAHN_TOKEN` from its MCP server entry; a lead's
  shell has none.

## What changed

- `config::ResumeConfig`: a `[resume]` table with `interval_minutes`
  (default 5, 0 off) and `[resume.projects.<KEY>]` tables with `worker`,
  `repo` (required), `systemslab` and `systemslab_url`
  (crates/autobahn-client/src/config.rs).
- `experiment::resume_configured`: one `resume` pass per configured
  project, with the project's worker and repository, the client's token and
  server, after `check_dispatch` and `require_env` on the worker.
  `experiment::resume_configured_every`: a pass at start, then every
  interval, re-reading client.toml each time, logging each outcome
  (crates/autobahn-client/src/experiment.rs).
- `main.rs` spawns it next to `resume_kept_releases_every`, in the block a
  dispatched worker's client skips. `AUTOBAHN_TEST_RESUME_EVERY_MS`
  shortens the interval in debug builds.
- `Dispatcher::current_config` returns the re-read client.toml.
- The `resume` command's `--worker`, `--repo`, `--systemslab` and
  `--systemslab-url` default to the project's table.
- `Lab` is `Sync` so a pass runs in a spawned task; the `systemslab` call
  runs under `block_in_place` on a multi-thread runtime.
- Docs: design.md "Park and resume", README "Experiment tasks",
  docs/agents.md; skills `experiment`, `lead-resume`, `lead-suspend`,
  `delegate` (plugin 0.4.12); the MCP instructions and the park warning.

## Decisions

- Option 1 of the task: a loop in the MCP client, using the token the
  client already has. A lead's machine always has a client connected while
  a lead works, and the token is already in its MCP entry, so there is
  nothing to install and no token file to manage. Option 2 (an installer
  for a LaunchAgent and a systemd timer reading a token file) needs the
  owner to write a token file once per machine and keep it rotated, and
  would have been a second thing to set up after the first one (the timer
  in the README) was not.
- Running only while a client is connected is enough here: a resumed
  attempt waits for a lead's review anyway, and the first pass runs at
  client start, so an experiment that finishes overnight is dispatched as
  the next session opens. The cost is the resumed worker's run time
  (140 s for the pilot's write-up, AB-152, in the 2026-12-08 entry) before
  its result can be reviewed, instead of none. The `resume` command stays
  for a machine where no session stays connected.
- The worker comes from `[resume.projects.<KEY>]`, per project, so INFRA
  can use claude-opus for experiment write-ups and another project another
  worker.
- `repo` is required. Without it the worktree would be made from whatever
  checkout the session's client started in, which for a lead of one project
  running in another repository is the wrong repository.
- Only listed projects are resumed. A project with no table has no worker
  to choose, and a session's client should not dispatch work for projects
  nobody configured.
- Double dispatch: passes on one state directory share the project lock
  and `resumed.json`; `dispatch` claims the task before returning
  (dispatch.rs, the `claim_task` call in `dispatch_with`), so a later pass
  sees the lease and skips it; and `dispatch` refuses a task with an
  unfinished job on the machine. Two state directories racing reach the
  server's claim, and the loser's dispatch fails and counts one of its
  three tries.
- A project whose worker fails `check_dispatch` or `require_env` is logged
  and skipped before the pass, so it counts no try, as the CLI does
  (AB-154).

## Ruled out

- A LaunchAgent/systemd installer with a token file (option 2), for the
  reasons above. Reopen if leads need resumes on a machine where no session
  is connected for hours and the delay matters.
- Taking the worker from a single client-wide setting: INFRA needs a
  different worker for write-ups than other projects. Reopen if a project
  needs a different worker per task rather than per project.

This reverses the 2026-12-08 entry's ruled-out "a running client's
background check", which assumed a timer would be set up. It was not, and
the CLI could not run from a lead's shell without a token.

## Until it is installed

A lead whose client predates this, or whose project has no table,
resumes by hand: the `lead-resume` skill lists parked experiment tasks,
checks each park line's experiment with the SystemsLab `get_experiment`
tool, and dispatches a task whose experiments are all terminal. The
`experiment` skill, "Reviewing a parked attempt", says the same.

## Limits

- The `systemslab` call is killed with its process group after
  `experiment::LAB_TIMEOUT` (60 s) and the experiment counts as unreadable
  for that pass (8d17a85). Before that commit it had no timeout: the pass
  holds `<state_dir>/experiments/<PROJECT>/lock` across the call, so a hung
  CLI stopped every resumer on the state directory (every session's client
  and the `resume` CLI) from passing over that project until the hung
  client exited, with nothing logged. A review of f9435e2 found this with a
  sleeping stub.
- Outcomes go to the client's stderr. Its default filter is `warn`, so
  f9435e2's `info` lines for a dispatch and a lock skip did not show;
  8d17a85 logs them and every failure at `warn`, and leaves `Waiting` at
  `info`. A lead does not read stderr: a task that is stale, gave up, or
  unreadable for 3 passes gets a progress note, as before, and a dispatch
  shows as a new job and attempt.
- The resuming client is whichever took the project's lock, often another
  project's session. A job records its dispatcher's session, and `notices`
  tells that session first and the profile's other sessions after
  `FALLBACK_DELAY` (30 minutes). 8d17a85 sets `JobOptions::no_session` for a
  resumed job, so every session of the profile hears at once. A session in
  another Claude Code profile on the same state directory is still not told.
  Reopen if leads run in a profile other than the resuming client's.
- `resumed.json` is per state directory, so the unreadable counter is
  shared by every client on it: with N sessions connected the unreadable
  note fires after about 3/N intervals.
- Considered and not done: a progress note on the task for each resumed
  dispatch. The job and its attempt already show it; reopen if leads miss
  resumed jobs.

## Verification

- `a_running_client_resumes_parked_experiment_tasks_with_the_configured_worker`
  (crates/autobahn-client/tests/supervisor.rs): starts the client binary
  with `[resume.projects.WEB]` naming worker `writeup` and a stub
  `systemslab`; with no tool call, the task whose experiment is `success`
  goes to `review` with one attempt by `writeup`, the task whose
  experiment is `running` stays `blocked`, unleased, with no attempt for
  1.5 s (about 7 passes at 200 ms), and is dispatched once its stub state
  becomes `failure`.
- Mutation checks, each run against that test: not spawning the loop in
  `main.rs` failed it (WEB-8 still blocked after 60 s); counting `running`
  as terminal in `check` failed it (WEB-9 went to `review`); passing
  `"pi-local"` instead of the project's worker failed it (WEB-8 claimed by
  the gated `pi-local` worker, never reached review).
- `a_hung_systemslab_times_out_and_frees_the_lock` (experiment.rs): a stub
  CLI that starts `sleep 300` and waits, with a 1 s timeout. The pass returns
  in about 1 s with the experiment unreadable and nothing dispatched, the
  project lock can be taken within 5 s, and the `sleep` child is gone. In
  the parallel lib suite the lock was seen held for up to about 0.7 s after
  the pass. `lsof` named no holder; I infer, without having confirmed it,
  that another test's spawn held the descriptor between fork and exec. A pass waits for the lock, so this does not skip a project.
  Mutations: killing only the direct child (`child.kill()` instead of
  `killpg`) failed it ("sleep … outlived the timeout"); a 1000x deadline
  failed it after 300 s on the elapsed-time assert.
- `a_workers_client_does_not_resume_parked_experiment_tasks`
  (supervisor.rs): a client started with `AUTOBAHN_WORKER` set leaves a
  parked task whose experiment succeeded blocked with no attempt for 3 s.
  Removing the `in_worker` return in `main.rs` failed it.
- `a_dispatch_records_the_dispatchers_session_and_socket` (supervisor.rs)
  now also dispatches with `no_session` and checks the record has the
  profile but no session or socket. Ignoring `no_session` in `dispatch.rs`
  failed it.
- `resume_takes_its_worker_per_project` (config.rs): per-project worker,
  key case, default and 0 interval, and refusal of a table without `repo`.
