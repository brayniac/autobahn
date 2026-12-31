---
name: experiment
description: File, run and review an autobahn experiment task — a question answered by measurement on SystemsLab rather than a change to merge. The lead files it from the template (question, prediction and the result that refutes it, arms, control, noise floor, host class and image, budget, deliverable); the worker checks list_hosts, submits, records the experiment ids, and parks the task with `autobahn-park:` lines instead of waiting; a running autobahn-client re-dispatches it when every experiment has finished, for projects in client.toml's `[resume.projects]`; the resumed worker writes the results to an `experiments/<ref>-<slug>` doc with measured and inferred claims kept apart; the lead reviews the method with references/method-review.md. Use when filing or working a task labelled `experiment`, when a question would otherwise be answered by running SystemsLab jobs in a lead session, and when reviewing an experiment attempt.
---

# experiment

An experiment task asks a question and answers it with measurements. It
carries the label `experiment`. Its deliverable is a document, not a merge.
Examples: does this flake need CPU oversubscription; which of three
algorithms is fastest on this workload; is this flake fixed.

`autobahn-client` dispatches a task labelled `experiment` with its own
prompt (`prompt_template` `autobahn-experiment`), which includes this skill.

The method rules come from other skills. This one cites them and does not
repeat them:

- `cs:bench`: state the question and refutation first, an A-vs-A noise
  floor, interleaved arms, at least four runs a side, every number with its
  command, conditions and run count.
- `cs:debug`: for an intermittent failure, size the runs from the failure
  rate and carry a positive control in every sweep.
- `cs:interpret`: whether two sets of runs differ, and how many runs that
  takes.
- `local-lab:lab`: the rack's hosts, guest images and VMs.
- The `delegate` skill's `references/systemslab.md`: what any task that uses
  SystemsLab must state (instance URL, context, budget, ledger, handoff
  contents). An experiment task states all of it. The one difference is
  waiting: an experiment task parks instead of stopping at its time cap
  (below).

## Filing: the task body

The lead fills in every section when filing. A worker that finds one empty
asks in its handoff and does not guess.

```markdown
## Question
One question, answerable yes/no or by a ranking.

## Prediction
What the lead expects, and the result that would refute it, both stated
before any run.

## Arms
Each configuration that runs, and the one thing that varies between them.

## Control
A case where the mechanism predicts no effect (or a known positive), and
what it should show.

## Noise floor
Runs per arm, and how the run-to-run spread is measured (an A-vs-A pair,
or repeats of one arm).

## Host class and image
SystemsLab instance URL, host tag (from list_hosts), guest image and vCPU
count, and why that class.

## Budget
Whether the worker may submit, at most how many experiments and
host-hours, the context id or "create one", and the ledger path.

## Deliverable
The doc `experiments/<ref>-<slug>`, a journal entry if the project keeps
one, and what the doc must answer.
```

Add the label `experiment` (`create_task` `labels: ["experiment"]`).

### Choosing the host class

- List the instance's hosts first: the SystemsLab MCP tool `list_hosts`,
  or `systemslab host list`. Pick a tag that has at least one
  host and is not held for another experiment. A tag with no idle host
  queues behind whatever is running; say so in the body.
- Use the cheapest class that can show the effect. A guest VM
  (`anvil-vm`, `local-lab:lab`) is enough for a kernel, distro or CPU-count
  question. Bare metal is for questions about the hardware: counters, NVMe,
  NUMA, frequency.
- When the question is about CPU count, pin it inside one guest with
  `taskset` rather than comparing two host classes, so only one thing
  varies.

### Choosing run counts

- For a rate (a failure that happens in some runs), size each arm so the
  predicted difference is several standard errors: at a rate near 0 or 1,
  1000 iterations per arm resolve a few percent; near 0.5 they resolve
  about ±3%. `cs:debug` has the sizing.
- For a timing, at least four runs per arm, interleaved, plus an A-vs-A
  pair for the floor (`cs:bench`).
- Several measurements can share one SystemsLab experiment when they run on
  the same host one after another. That saves queue time; it does not count
  as independent hosts.

## Rack rules

- SystemsLab runs one job per host. An experiment holds its host until it
  ends, so two arms in one experiment run one after the other, and two
  experiments on one tag queue unless the tag has two idle hosts.
- Never ssh to a hypervisor (hv01-hv03) or change one by hand. Everything
  on the rack goes through SystemsLab jobs (`local-lab:lab`).
- Check `list_hosts` (MCP) or `systemslab host list` before planning.
- Set the instance on every command (`--systemslab-url` or
  `SYSTEMSLAB_URL=<url>`), as the task body gives it.

## Working the task

1. Read the body. Check every section is filled in. List the hosts
   (`list_hosts` or `systemslab host list`).
2. Write the spec. Check it with `systemslab evaluate` before submitting.
   Put the prediction and the refutation in the context's description
   before the first run; the description's timestamp is the record that
   the prediction came first.
3. Submit within the budget. Record each experiment id in the ledger and in
   the handoff file as soon as it is returned.
4. Wait or park:
   - Park when the experiments will take longer than about a quarter of the
     job's time cap or the idle timeout (20 minutes by default), or when
     they are queued behind other work.
   - To park: put one line per experiment in the handoff file,
     `autobahn-park: systemslab <experiment id>`, with the rest of the
     handoff (what was submitted, the spec path, the context id, what is
     left), then end the job. The supervisor moves the task to `blocked`
     instead of `review`. A running autobahn-client dispatches the task
     again, to the worker in client.toml's `[resume.projects.<PROJECT>]`,
     once every listed experiment is in a terminal state. Do not
     write an `autobahn-park:` line for any other reason: it parks the task.
     Only a job dispatched with the experiment prompt parks, and a line
     inside a ```` ``` ```` or `~~~` fence does not count, so quote one in a
     fence when a handoff must show it.
   - A short experiment may be waited for in the job: call `extend_job`
     with the minutes needed, then run one blocking command
     (`systemslab experiment monitor <id>`). Never poll in model turns:
     no loop of `get_experiment`, `experiment show` or sleep-and-check
     tool calls. Each turn costs tokens; a blocking call costs none.
5. When resumed, the previous handoff lists the ids. Read each run's
   output (`systemslab logs`, artifacts) from runs whose state is
   `success`. A green experiment whose work was skipped is not a result.
   If no run succeeded (every one is `failure`, `error`, `cancelled` or
   `timeout`), say so in Results with each id, its state and the error
   from its logs, and do not re-submit beyond the budget the task states.
   Re-submitting within the budget means parking again on the new ids
   only.
6. Write the deliverable (below). If the result calls for a code change,
   file it as a new task with `create_task` and cite the doc; do not make
   the change in this task.
7. Write the handoff with a Results section (below), then end the job.

## The deliverable

- An autobahn doc named `experiments/<task ref>-<slug>`, for example
  `experiments/AB-151-vfork-window-cpus` (`write_doc`).
- A journal entry when the project keeps one (`docs/journal/`), citing the
  doc and the experiment ids.
- The doc has: the question; the prediction as filed; the method (arms,
  control, host, image, runs per arm); a Results section split as below;
  the conclusion; differences from any earlier measurement of the same
  thing, each explained or listed as open; and follow-up tasks filed.
- The conclusion states one result claim per compared metric, naming the
  experiment ids it rests on, in one of these forms where it fits:
  - `Significant: <metric> differs by <Y>; the noise floor is <X>.` The
    difference is outside the floor measured by repeats of one arm or an
    A-vs-A pair.
  - `Indeterminate: <metric> differs by <Y>, within the noise floor of <X>.`
    The difference is reported as no measured change.
  - `Valid for <metric> comparison: <condition>.`, for example `Valid for
    latency comparison: both servers sustained the open-loop throughput of
    <X>.` It is always paired with a `Significant` or `Indeterminate` claim
    about the same metric.

  `<X>` and `<Y>` carry units and the statistic (p50, p99, mean). The method
  review (`references/method-review.md`, item 7) fails a compared metric with
  no result claim, a `Significant` claim whose difference is within the
  floor, and a `Valid for` claim whose condition a run did not meet. A claim
  in another form is reviewed on its evidence.

### Measured and inferred

The Results section in the doc and in the handoff has two parts:

- Measured: every number, each with its experiment id, the command that
  produced it, the arm, and the run count. A number with no experiment id
  is not measured.
- Inferred: every claim that comes from reasoning, reading code, or
  extrapolating, labelled as such, with what it rests on.

One run is one run. Say how many runs a claim rests on.

## Reviewing a parked attempt

A job whose worker parked ends with the task in `blocked`, and its attempt
holds the plan but no results. Review it for method at park time: the
prediction and refutation, the arms, the control and the noise floor were
written before the run (in the context description and the handoff), and
the submitted experiments match them. Use the method review below with the
results checks marked not applicable, and record it with `review_attempt`
on the parked attempt. A plan that fails that review is cheaper to stop
now, before the lab runs: cancel the experiments and send the task back.
The resumed attempt gets the full method review, results included.

To stop a parked task from resuming, remove its `experiment` label
(`update_task`), or record a handoff on it with no `autobahn-park:` lines.
The resume check lists only `blocked` tasks labelled `experiment`
whose latest handoff has park lines.

Resuming is automatic only for a project listed under `[resume.projects]`
in client.toml on the lead's machine, and only while some session's
autobahn-client is connected (it checks at start and every 5 minutes). For
a project that is not listed, the lead resumes by hand: for each parked
task, read the ids from its latest handoff's park lines, check each with
the SystemsLab `get_experiment` tool, and `dispatch` the task once every
one is in a terminal state (`success`, `failure`, `error`, `cancelled`,
`timeout`). A task that already has a job is refused by `dispatch`, so a
hand dispatch and the client's check cannot both start one.

Pass `role` to that `dispatch` when a job with a factory role parked the
task: `list_handoffs` shows the role on the handoff it wrote. A dispatch
with no role of such a task is refused, also after a later handoff with no
role (yours, or a worker's), because it would run the task under the
worker's own token. To let the role go on purpose, write a handoff on the
task yourself, with your own token and not a worker's, with the line
`autobahn-role: none`; a held actor's, a worker actor's or a job's line does
not count. Keep the task's `autobahn-park:` lines in that handoff if the
client's check is to dispatch the task; without them it skips the task, and
you dispatch it yourself.

## Completing

The lead reviews the attempt for method with
[references/method-review.md](references/method-review.md), dispatched as a
fresh agent (not a fork), and records it with `review_attempt`, passing
`prompt_template: "autobahn-experiment-review"` and, as
`prompt_template_version`, the file's sha256
(`shasum -a 256 references/method-review.md`). When the verdict is accept, the lead completes the
task with the doc's path in the summary. There is no code review unless the
deliverable includes code to merge.
