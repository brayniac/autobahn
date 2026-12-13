---
status: shipped
opened: 2026-12-13
updated: 2026-12-13
task: AB-80
branch: task/ab-80
prs: []
---

# Keep shared daemons at job end, and stop inference engines during a job

## Goal

The job-end sweep of [2026-12-12-job-end-orphans.md](2026-12-12-job-end-orphans.md)
kills every process carrying the job's `AUTOBAHN_WORKER`, including a shared
daemon such as `sccache` that a worker started first. It also acts only at job
end, so a worker could run an inference engine for the whole job. Design:
docs/inference-gateway.md, A6.

## What shipped

- `[sweep] keep` in client.toml (`config::SweepConfig`), copied into the
  job's `Spec`, applied by `procs::sweep_job_processes`.
- `procs::find_job_engines` and `supervisor::EngineWatch`: every 30 s,
  SIGTERM then SIGKILL after 5 s to a marked known engine with a listening TCP
  socket.
- `procs::listening_ports` in the warnings of the sweep and the check.
- One line in the worker prompt template; the template version changed.
- docs/design.md, "Ending a job's processes"; README; CHANGELOG.

## Decisions

- A process of `git` also has the name `git-<first argument>`. On macOS with
  Apple's git, `git credential-cache store` started a daemon whose executable
  was `.../usr/bin/git` and whose command line was `git
  credential-cache--daemon <socket>`, so the name in the default list would
  not have matched the executable alone.
- The keep list does not apply to process-group kills. `ps` showed that
  credential daemon in the process group of the command that started it, so a
  group kill still ends it. Reopen if a killed credential cache costs a job
  or a session something.
- `ssh` is not in the default keep list (owner decision, 2026-12-13). The
  list first had it, for `ControlPersist` masters. A worker's `ssh -fN -L`
  tunnel would then be kept indefinitely, and a kept master's `ProxyCommand`
  child carries the marker and is killed anyway. Reopen if killing
  `ControlPersist` masters costs other sessions something for users who have
  not added `ssh` to `[sweep] keep`.
- The prompt line says "on this machine", because experiment workers get it
  too and their subject may be an engine on a rack host.
- The keep list also applies to the in-job check, so a name on it is never
  signalled by either.
- The command-line match requires `argv[0]`, `-m <module>`, or a script path
  in the interpreter's script position, so that `pip install vllm` or a test
  server with a `vllm` directory among its arguments is not taken.
- The engine check does not wait for its 5 s before the job can end: SIGKILL
  is a timer in the worker loop, and the job-end sweep kills what is left.
- macOS has no `struct socket_fdinfo` in `libc`; `listening_ports` reads it
  by offsets taken from `<sys/proc_info.h>`, and
  `a_listening_socket_is_reported_with_its_port` checks them against a socket
  the test opens.

## Ruled out

- Matching engines on any argument containing an engine name: it takes
  unrelated listeners. Reopen if an engine is missed because of the narrower
  match.

## Verification

`cargo test -p autobahn-client --test supervisor -- engine keep_list`: 3
passed on macOS. Mutations, each run once:

| Mutation | Red test |
| --- | --- |
| Keep list ignored in the sweep | `the_job_end_keeps_a_process_on_the_keep_list` |
| No in-job check | `an_engine_is_stopped_while_the_job_runs`, `only_known_engines_are_stopped_while_the_job_runs` |
| Every listener is an engine | `only_known_engines_are_stopped_while_the_job_runs` |

After the merge of 86bf3d6 and the removal of `ssh` from the default, the
workspace tests passed on macOS. With the in-job check disabled again,
`only_known_engines_are_stopped_while_the_job_runs` failed and left no helper
running (77d1c84).

The Linux socket reading was not run.

## Left to do

Known gaps (docs/design.md, "Not found by the engine check"): `env -i`,
launchd, Apple platform binaries, Unix sockets, and `python -m mlx_lm
server`.
