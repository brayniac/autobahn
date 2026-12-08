---
status: open
opened: 2026-12-08
updated: 2026-12-08
task: AB-148
branch: task/ab-148
prs: []
---
# Experiment tasks: SystemsLab questions as tasks that park and get a method review

## Goal

Let a headless worker answer a question by measurement (a SystemsLab run)
instead of the lead doing it in its own session, as for AB-144, whose four
runs are in `2026-12-07-exe-path-vfork-window.md`. The worker must not be
stopped by the idle timeout while the lab runs, and the attempt must be
reviewed for method rather than code.

Outcome so far: the convention, prompt, park/resume path and method review
are built and tested (below). The pilot (AB-152) and the measured token
comparison of parking against waiting have not run; see "Left to do".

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
  path use `experiment::success_state`, which returns `blocked` when the
  succeeded worker's handoff has `autobahn-park: systemslab <uuid>` lines.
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
  owner prefers not to run a second timer.
- Readiness: `systemslab api api/v1/experiment/<id>` and its `state` field.
  `experiment show` prints a table for people and has no JSON output in CLI
  170.0.0; the API returns JSON. An unreadable state counts as not finished.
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

Not measured: the pilot has not run, so no attempt has parked. What follows
is inferred from one earlier attempt and is to be replaced by the pilot's
numbers.

- Measured (attempt 01a251e7, AB-144, claude-sonnet-5-5, 16 turns, via
  `attempt_usage`): context at the first turn 44,578 tokens, cache writes
  45,102 tokens over the whole attempt, notional cost $0.35, of which cache
  writes $0.18.
- Inferred: a parked experiment pays one extra session start, about the
  first-turn context of a fresh worker (about 45k tokens written to cache)
  plus the turns the resumed worker spends re-reading the handoff and the
  runs. A worker that waits in a blocking call pays nothing while it blocks,
  but if the wait is longer than the prompt cache's lifetime, the next turn
  writes its whole context to cache again, which is at least as large as a
  fresh start's. So for waits longer than the cache lifetime the token cost
  is about the same either way, and parking also frees the job's slot and
  is not bounded by `max_minutes`.

## Ruled out

- See Decisions for the new task state, `maintain` as the trigger, and the
  running-client background check.

## Review findings

None yet.

## Left to do

- Pilot AB-152 (filed, backlog, labelled `experiment`): needs a client with
  this change installed and a `resume` timer (or a manual `autobahn-client
  resume AB --worker <W>` run) with a dispatcher token. Then a method review
  recorded on its attempt, and its doc compared with the AB-144 table.
- Record the parked attempts' total usage from the pilot, and a waiting run
  if one is made, in place of the inferred section above.
