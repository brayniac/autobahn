# Tasks that use SystemsLab

A SystemsLab experiment holds an exclusive host for as long as it runs, can
wait in a queue for hours, and can cost money on a cloud-backed instance. A
worker that submits experiments and then hits its time limit while waiting
leaves running experiments that no one is watching and no handoff that names
them. The rules below prevent that.

`sl-preflight`, `sl-study`, `sl-wait` and `sl-collect` are in the
`scripts/` directory of the `systemslab` skill, in the `systemslab` plugin
that SystemsLab publishes. Its `systemslab-study` skill, step 5, states the
same rules from the study's side.

A task whose deliverable is a measurement, not code, is an experiment task:
label it `experiment` and file it with the `experiment` skill's template.
That skill builds on this file and changes two rules: its worker parks the
task while the lab runs instead of stopping at its time cap, and it may
call `extend_job` and block on one command to wait for a short
experiment.

## Who submits

The lead session submits and owns the experiment ids. A worker writes and
checks specs (`sl-preflight` or `systemslab evaluate`), analyses runs it is
given, and writes code. It does not submit unless the task body says it may
and gives a budget.

## What the task body states

- The instance URL. The worker sets it on its commands instead of relying
  on `SYSTEMSLAB_URL` from its environment.
- The context id to submit into, or that the worker must not create one.
- Whether the worker may submit. If it may: at most how many experiments,
  how many host-hours, and how much money.
- The ledger path (for example the `sl-study` directory) where every
  submission is recorded as it happens.
- What the handoff must contain: every experiment id submitted and its
  state, the context id and the ledger path, even when nothing has finished.
- That the worker uses the SystemsLab CLI, not the MCP tools, unless the
  task says the MCP server works headless on that instance.
- The worker's time cap in minutes, and how long before it the worker stops
  to write its handoff. The cap is the worker's `max_minutes` in
  `client.toml` (240 when unset); `list_workers` does not report it. A
  worker with the autobahn-client MCP server can read it as
  `max_deadline_ms` from `job_status` for its own job (the id is in
  `$AUTOBAHN_WORKER`); one without it cannot look it up.
- That the worker does not call `extend_job` to wait for experiments. The
  worker's prompt suggests `extend_job` before a long remote wait, so the
  task body has to say this.

## Time limits

A worker's `max_minutes` covers waiting as well as working. The worker
submits early, records the ids, and stops at the point the task body names,
with a handoff, rather than blocking on `sl-wait`, `experiment monitor` or
`wait_for_experiment` until it is stopped. `extend_job` defers only the
idle stop and cannot pass `max_minutes`, so a worker that extends its job
to wait on an experiment still ends at the cap with the experiment
unwatched. Scoring finished runs is a separate task or the lead's job in a
later session.

## Reviewing the attempt

- Check every experiment id the handoff names with `systemslab experiment
  show <id>` on the stated instance, and that the ledger lists the same ids.
- Check the context for experiments the handoff does not name
  (`systemslab experiment list --context <ctx>`).
- A result claim needs the run's own output: a result line or file the job
  wrote, from a run whose state is `success`. A green experiment whose work
  was skipped is not a result.
- An experiment still running when the job ended belongs to the lead now.
  Record its id in the task, and keep it watched or hand it on.
