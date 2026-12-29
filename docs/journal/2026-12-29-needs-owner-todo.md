---
status: shipped
opened: 2026-12-29
updated: 2026-12-29
task: AB-3986
branch: task/ab-3986
prs: []
---
# Every decision a structured question, every owner action a to-do

## Goal

The web inbox's "Unstructured" section ("Tasks labelled needs-owner with
the question in the task body. Answer by editing the task.") made the
owner dig into tasks, and conflated three things, only one of which is a
question: an answered question whose remaining step is the owner's own
action, a pure action or dated reminder, and a genuine decision that
should have been an `ask_owner` question. Replace the section with a
one-line "Waiting on you" to-do list and a hygiene count, and make the
label contract explicit in the lead skills.

## Decisions

- The `needs-owner` contract, stated verbatim in the delegate,
  lead-resume, lead-suspend and research skills and checked by
  `crates/autobahn-client/tests/skill.rs`
  (`the_skills_state_the_needs_owner_contract`): the label never stands
  without a question record; unattended, an owner decision is asked with
  `ask_owner`, which adds the label itself, and adding the label for a
  question that was never asked is forbidden; a labelled task with no
  question record is converted on sight — a decision becomes an
  `ask_owner` question, a pure owner action or dated reminder loses the
  label (the task body keeps the action).
- The one labelled state without an open question is deliberate: an
  answered question applied with the owner's remaining step as the
  applied note's first line, label re-added. The inbox renders it as a
  "Waiting on you" to-do (`Service::owner_action_tasks`,
  `crates/autobahn-server/src/service/questions.rs`): the latest answered
  or applied question's applied note's first line, else the answer
  note's, else the answer id. The procedure is in
  `plugins/autobahn-skills/skills/lead-resume/references/unattended.md`,
  "Owner questions" step 2.
- A labelled task with no open, answered or applied question is lead
  hygiene debt: `Service::unconverted_owner_tasks` counts it and
  `/inbox` shows only the count ("needs conversion"), no list — after
  the skills half it marks a lead that broke the rule, not something the
  owner reads. A task whose only questions are withdrawn counts here too,
  so nothing silently disappears from the partition of the old set.
- `/inbox.json` replaces `unstructured` with `waiting` (`reference`,
  `project`, `title`, `action`) and `needs_conversion`
  (`crates/autobahn-server/src/web/app.rs`, `web/mod.rs`,
  `web/src/pages/Inbox.svelte`). A task with an open question renders
  once, in the questions list, as before (the queries exclude it from
  both new shapes).
- AB-3697's `tasks.blocked_on` (migration 0032,
  `docs/journal/2026-12-28-blocked-on.md`) already gives the state-level
  person/machine distinction; this change is only about the label's
  rendering and the skills contract, so no schema change.

## Ruled out

- Keeping a list (not a count) for unconverted tasks: the owner feedback
  that opened AB-3986 was exactly against reading such tasks. Reopen if
  leads leave debt standing long enough that someone needs the refs on
  the page rather than from `search_tasks` with `label: "needs-owner"`.
- A dedicated "owner action" column or field on tasks: the applied note
  already carries the action, and AB-3697 ruled similarly against a
  second mechanism for one feed rule. Reopen if first-line-of-note proves
  too lossy for real to-dos.
- Forbidding the label without an *open* question flatly: it would erase
  the answered-and-applied owner-action state the "Waiting on you" list
  is built from (AB-3967's rotation was the motivating case).

## Left to do

- The overview badge still counts any open needs-owner task as "Needs
  you" (`NEEDS_OWNER_LABEL` in `crates/autobahn-server/src/web/mod.rs`);
  whether an unconverted task should instead count as lead debt there is
  its own question.

## How to verify

`cargo test --locked --workspace` (the renderings:
`inbox_shows_owner_questions` in `crates/autobahn-server/tests/web.rs`;
the contract: `the_skills_state_the_needs_owner_contract` in
`crates/autobahn-client/tests/skill.rs`); `npm test` and `npm run build`
in `web/` (`web/test/inbox.test.ts`, "Inbox owner to-dos").
