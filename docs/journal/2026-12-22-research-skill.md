---
status: shipped
opened: 2026-12-22
updated: 2026-12-22
task: AB-2261
branch: task/ab-2261
prs: []
---

# A `research` skill for reading research flags

## Goal

Research flags were answered from the abstract alone, with one sentence.
The owner asked for a skill in `plugins/autobahn-skills/skills/research/`
that reads the papers that may matter, records what the project can learn,
files the tasks that follow, and answers the flag. The owner's decisions of
2026-12-22, recorded in the AB-2261 task body: the record is an autobahn
project doc at `research/<flag ref>-<slug>`, not a file in the project's
repository; a dispatched worker reads and the lead answers.

Prior work: [2026-12-14-research-flags.md](2026-12-14-research-flags.md)
(AB-523), which makes proposed tasks the inbox and names a `lead-resume`
step as the cadence.

## What shipped

- `plugins/autobahn-skills/skills/research/SKILL.md`: triage (lead),
  reading (worker), review and answer (lead), and the server rules each
  step depends on, cited by file and line.
- `references/reading-task.md`: the body of a `research-read` task, with the
  whole worker procedure and the doc's sections.
- One paragraph in `lead-resume` step 5 and one in `delegate` step 2 that
  point at the skill.
- `crates/autobahn-client/tests/skill.rs` checks the new skill's tool table
  and frontmatter.

Verification: `cargo test -p autobahn-client --test skill`, 8 passed.
Replacing `accept_task` with `accept_taskx` in the skill's table made
`every_tool_in_the_skills_exists` fail, so the new entry is checked.

## Decisions

- The worker reads in a separate task labelled `research-read`, not on the
  flag. A proposed task cannot be claimed or completed
  (`crates/autobahn-server/src/service/tasks.rs:1027`, `:1347`), `dispatch`
  claims (`crates/autobahn-client/src/dispatch.rs:1344`), and accepting the
  flag to make it dispatchable would be the "relevant" answer, which the
  researcher reads once (`run_feedback` in `crates/researcher/src/post.rs`).
  Reopen if the server gains a way to lease a proposed task without
  accepting it.
- The answer form follows the flag's `proposed` field, not only its body.
  AB-219 was filed with the label-and-complete body and later marked
  proposed (its history has `reproposed: true`); `complete_task` refuses it.
  The researcher's `answer` (`post.rs:1445`) reads an accept as relevant and
  a decline as not relevant whatever the labels, so accept or decline gives
  the answer that body asks for. A flag that is not proposed cannot be
  accepted (`tasks.rs:871`). If its history already has an accept or a
  decline, the researcher reads that answer before the state
  (`post.rs:1479`), so the lead completes it without a label. Only a
  not-proposed flag with neither event takes label and complete; cancelling
  it is read as no answer. Open flags with `proposed: false` are common:
  about 60 were open on 2026-12-22 (about 40 in `review` with worker
  attempts, one in `ready`, about 17 in `backlog`), and every one checked
  has a `task_accepted` event. They were accepted earlier to be worked, and
  left open; triage lists them after the proposed flags and completes them
  per the first case.
- Tasks the worker files are checked for `proposed` at review. They arrive
  proposed only if the worker's actor is held (`tasks.rs:509`): new actors
  are trusted, the `worker` role is held
  (`crates/autobahn-server/src/service/roles.rs:117`, `:126`). Losing
  `can_accept` at `record_attempt`
  (`crates/autobahn-server/src/service/training.rs:722`) does not make
  them proposed.
- The reading task's body carries the whole procedure. pi workers run with
  `--no-skills`, and the client copies only the `experiment` skill into a
  prompt (`dispatch.rs:4579`). Reopen if the client gets a prompt template
  for `research-read`.
- pi workers also run with `--no-mcp`
  (`crates/autobahn-client/src/config.rs:13`), so the template gives a
  fallback for `write_doc` and `create_task` as the experiment prompt does
  (`dispatch.rs:4648-4651`): the doc's full text and the tasks go in the
  handoff, and the lead writes and files them at review.
- The worker does not touch the flag. A job token is refused `log_progress`
  and `update_task` on any task but its own (CHANGELOG, AB-2239), and the
  answer is the lead's.

## Ruled out

- One doc template file under `references/`: the doc's sections are already
  in the reading-task template, which the worker must have in its body.
- Dispatching on the flag after accepting it: that answers "relevant" before
  anyone has read the paper.

## Left to do

The lead tests the skill on real flags after review.
