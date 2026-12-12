---
status: shipped
opened: 2026-12-08
updated: 2026-12-09
task: AB-148
branch: task/ab-148
prs: [93]
---
# Experiment tasks: SystemsLab questions as tasks that park and get a method review

## Goal

Let a headless worker answer a question by measurement (a SystemsLab run)
instead of the lead doing it in its own session, as for AB-144, whose four
runs are in `2026-12-07-exe-path-vfork-window.md`. The worker must not be
stopped by the idle timeout while the lab runs, and the attempt must be
reviewed for method rather than code.

Outcome: the convention, prompt, park/resume path and method review shipped
in 0.1.16 (#93). The pilot, AB-152, parked on SystemsLab, was resumed by
`autobahn-client resume`, and passed a park-time method review. The
resumed attempt's method review (01a25b94) returned reject for the doc
text: one unsupported claim (that the environment was unchanged, when the
image build differed), one unsupported phrase ("worst condition"), a
Cargo.lock comparison not made, and a missing hypothesis. The lead applied
the corrections (autobahn doc `experiments/ab-152-vfork-window-cpus`). The
resumed worker had no autobahn MCP because `resume` ran without
`CLAUDE_CONFIG_DIR` (AB-154).

## Access check

A headless worker on this Mac reaches SystemsLab without a config change.
Measured on 2026-12-08 inside the AB-148 job: `systemslab` 170.0.0 is at
`~/.local/bin/systemslab`, `SYSTEMSLAB_URL=http://systemslab` is in the
worker's environment, and `systemslab experiment list --limit 2` and
`systemslab api api/v1/experiment/<id>` returned data. The MCP server in the
same session targets `http://delta:8090/` and `server_version` reported no
identity. Neither needed a login.

## What was built

- Skill `plugins/autobahn-skills/skills/experiment/SKILL.md`: the task
  template (question, prediction and refutation, arms, control, noise floor,
  host class and image, budget, deliverable), how to choose the host class
  and run counts, the rack rules, the park protocol, the deliverable, and the
  Measured/Inferred split. It cites `cs:bench`, `cs:debug`, `cs:interpret`,
  `local-lab:lab` and the delegate skill's `references/systemslab.md`.
  `references/method-review.md` is the reviewer's brief.
  `crates/autobahn-client/tests/skill.rs`
  (`the_experiment_skill_states_its_rules`) checks the required parts and that
  the skill's park line matches `experiment::PARK_PREFIX`.
- Prompt: `dispatch::prompt_template_name` picks `autobahn-experiment` for a
  task labelled `experiment`; `render_prompt` adds `TPL_EXPERIMENT` and the
  skill's text. `prompt_template_version_of` hashes the same sentinel renders
  with the label set. The `autobahn-dispatch` render and version are
  unchanged for unlabelled tasks. The supervisor records the spec's template
  name on the attempt instead of the constant.
- Park: `dispatch::release_after_finish` and the supervisor's kept-release
  path use `experiment::success_state(body, experiment)`, which returns
  `blocked` when the job was dispatched with the `autobahn-experiment`
  template and the succeeded worker's handoff has
  `autobahn-park: systemslab <uuid>` lines outside a code fence.
- Resume: `autobahn-client resume <PROJECT> --worker <W>`
  (`experiment::resume`, `experiment::main`).

## Decisions

- Parked state: reuse `blocked`, identified by the label `experiment` and
  park lines in the latest handoff. A new state needs a migration and changes
  to the claim and release SQL in `service/tasks.rs`, `attention`, search
  ordering, and every client that switches on states. The park lines already
  carry what a new state would add (which experiments). Cost: a parked task
  shows in `attention`'s blocked list, which is where the lead looks for
  waiting work anyway. Reopen if people need to tell "waiting on the lab"
  from "blocked on a decision" without opening the handoff.
- Park marker in the handoff body, not a separate file. The body is already
  saved in `finish_input` and sent by every release path, including the kept
  release that a later client start sends, so no new job-file field or
  recovery case was needed. The parser accepts only a whole line of prefix
  plus one UUID, so a mention inside prose does not park.
- Resume trigger: a separate timer-run command, `autobahn-client resume`,
  built like `maintain` (lock under the state directory, local record, retry
  cap). Ruled out: adding it to `maintain`, because `maintain` refuses any
  worker that can write outside the tracker (`triage_worker_problems`) and
  needs a GitHub repository; an experiment worker needs a shell. Ruled out: a
  running client's background check (as AB-100 does for kept releases),
  because it only runs while some session's stdio client is up, and a
  parked experiment may finish overnight with no session. Reopen if the
  owner prefers not to run a second timer. Reversed 2026-12-11 (AB-183):
  no timer was set up on the lead's machine and the CLI needs a token a
  lead's shell does not have, so parked tasks waited for a lead; a running
  client now resumes them
  ([2026-12-11-experiment-resume-loop.md](2026-12-11-experiment-resume-loop.md)).
- Readiness: `systemslab api api/v1/experiment/<id>` and its `state` field.
  `experiment show` prints a table for people and has no JSON output in CLI
  170.0.0; the API returns JSON. An unreadable state counts as not finished,
  but is reported as `Outcome::Unreadable`, makes the run exit 1, and after
  3 consecutive unreadable passes on one parked handoff adds one progress
  note (`experiment::UNREADABLE_NOTE_AFTER`). Round 1 treated it as plain
  waiting with exit 0; the round-1 review (attempt 01a256c6) showed an unset
  `SYSTEMSLAB_URL`, a 404 and a 400 all became silent waits.
- Parking needs the experiment template. Round 1 parked any successful job
  whose handoff had a park line; the round-1 review (attempt 01a256c6) reproduced an
  unlabelled task that quoted one ending `blocked` with nothing to resume
  it. Now the supervisor passes `spec.prompt_template ==
  EXPERIMENT_PROMPT_TEMPLATE_NAME` to `finish`, and `parked_experiments`
  skips lines inside ```` ``` ```` or `~~~` fences. Tests:
  `park_lines_park_only_an_experiment_job_outside_a_fence` (tests/dispatch.rs),
  `only_an_experiment_job_parks` and `park_lines_in_a_fence_are_text`
  (experiment.rs). Mutations (ignore the flag; disable fence detection)
  each failed the dispatch test.
- Per-task failures in `resume` (listing a task's handoffs, adding a note)
  are `Outcome::Error` for that task and the pass continues; a note is
  recorded in `noted` only after `log_progress` succeeds.
- Review of a parked attempt: method at park time (prediction, arms,
  control and floor written before the run), results on the resumed
  attempt (experiment skill, "Reviewing a parked attempt";
  `references/method-review.md`).
- Loop guard: `resumed.json` records the ids each dispatch started on. A
  parked handoff whose ids were all resumed on is not dispatched again (one
  progress note instead), and a handoff whose dispatch failed 3 times gets
  one note and stays blocked.
- Experiment jobs push normally (no `no_push`). The deliverable is a doc,
  but the skill also asks for a journal entry when the repository keeps one,
  and specs written in the worktree are worth keeping on the task branch.
- The skill keeps waiting in the job for a short experiment (`extend_job`
  plus one blocking `systemslab experiment monitor`), per the task, and
  forbids polling in model turns. The delegate skill's systemslab reference
  says not to `extend_job` for experiments; it now points experiment tasks
  at this skill.

## Token cost of parking against waiting

Measured on the pilot, AB-152, from each attempt's stream-json `result`
line (Claude Code's accounting; cost at API rates, the worker bills a
subscription). Both attempts ran claude-opus-5-5.

| Attempt | Turns | Duration | Output | Cache write | Cache read | Cost |
| --- | --- | --- | --- | --- | --- | --- |
| 01a25802 (submit, park) | 17 | 92 s | 7,593 | 70,045 | 967,319 | $0.91 |
| 01a25b8f (resume, results) | 18 | 140 s | 12,523 | 59,937 | 967,268 | $0.92 |
| Total | 35 | 232 s | 20,116 | 129,982 | 1,934,587 | $1.83 |

The experiment queued 87 minutes behind other jobs and ran about 41 s; no
worker ran during the queue. `resume` was run by hand about 15 h after the
experiment reached `success` (no resume timer is installed).

The resumed attempt's first turn had a 41,680-token context (29,608 written
to cache, 12,072 read). That is the measured cost of the second session
start, and it is close to the first-turn context of about 45k inferred
before the pilot (attempt 01a251e7). The rest of its 59,937 cache-write
tokens came from reading the results and writing the doc, which a waiting
worker would also have done. This worker had no autobahn MCP tools
(AB-154), so a normal resume's first turn would be larger, by an amount not
measured.

No waiting run was made, so the comparison with waiting is still inferred:
a worker blocked for 87 minutes would have held a job slot and, past the
prompt cache's 1-hour lifetime (both attempts' cache writes are
`ephemeral_1h`), re-written its context on the next turn.

## Ruled out

- A new task state for parked tasks. Reason: it needs a migration, changes
  to the claim and release SQL in `service/tasks.rs`, `attention`, search
  ordering, and every client that switches on states, for information the
  park lines already carry. Reopen if people need to tell "waiting on the
  lab" from "blocked on a decision" without opening the handoff.
- `maintain` as the resume trigger. Reason: `maintain` refuses any worker
  that can write outside the tracker (`triage_worker_problems`) and needs a
  GitHub repository, and an experiment worker needs a shell. Reopen if
  `maintain` gains a mode that dispatches non-triage workers.
- A running client's background check as the resume trigger (as AB-100
  does for kept releases). Reason: it runs only while some session's stdio
  client is up, and a parked experiment may finish overnight with no
  session. Reopen if the owner prefers not to run a second timer, or if
  clients gain a long-running daemon.
- Parking on park lines alone, without the experiment template (round 1).
  Reason: an unlabelled task whose worker quoted a park line ended
  `blocked`, and `resume` never lists it. Reopen if non-experiment tasks
  get their own resume path.

## Review findings

- Round-1 review (attempt 01a256c6, rejected): park lines parked any
  task (fixed, see Decisions); unreadable states were silent waits (fixed);
  a failed note was recorded as sent and aborted the pass (fixed); the
  CHANGELOG entry landed under 0.1.15 after the rebase (moved to
  Unreleased); delegate step 6, lead-suspend, the systemslab reference's
  rule count and `systemslab host list` were missing from the skills
  (added).

## Left to do

- AB-154: `resume` (observed in the pilot) and `maintain` (same
  `Dispatcher::worker_env` path) start the worker without the worker's
  `env` variables when the shell lacks them; the pilot's resumed worker ran
  in another Claude profile and its autobahn MCP returned 401.
- A default worker for `resume` (`[experiment] worker` in `client.toml`);
  `--worker` is required until then.
- A waiting run, if the comparison above needs a measured side.
