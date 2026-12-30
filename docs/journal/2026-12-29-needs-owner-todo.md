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

- An owner action is an `ask_owner` question of kind `action` (migration
  0033, `crates/autobahn-server/migrations/0033_question_kind.sql`): one
  plain line of at most 200 characters saying what the owner does, steps
  in `context`, options defaulting to `done`/`wont` with `done`
  recommended (`check_question` in
  `crates/autobahn-server/src/service/questions.rs`). The first attempt
  on this branch derived the to-do from the applied note's first line
  with the label re-added by hand; the T2 review showed that to-do
  vanishes when any later question on the task is answered or withdrawn,
  vanishes when the lead forgets the label, never leaves the list by
  itself, and renders arbitrary note text as an action. As a question it
  uses the existing storage, label handling, visibility and answer path;
  the owner ticks it off where questions are answered; and the answer
  wakes a lead (`owner_answered`) or the asking client
  (`client_questions`).
- With that, the label rule is absolute: `needs-owner` never stands
  without an *open* question. `Service::unconverted_owner_tasks`
  (`questions.rs`) counts labelled open tasks with no open question;
  `/inbox` shows only the count ("needs conversion"), no list — it marks
  a lead that broke the rule, not something the owner reads. A task whose
  only questions are withdrawn counts here too.
- The inbox (`inbox_data` in `crates/autobahn-server/src/web/mod.rs`)
  splits `open_questions` by kind: decisions stay question cards,
  actions are "Waiting on you" rows (`InboxWaiting` in `web/app.rs`: the
  line, the task link, the context folded, the answers as buttons through
  the existing answer path — `web/src/lib/ActionRow.svelte`, sharing
  `submitAnswer` in `web/src/lib/answer.ts` with the question card). One
  question renders once; a task with a decision and an action shows each
  once.
- The overview badge (`status_badge`, `overview_data` in `web/mod.rs`)
  counts what the inbox shows: open decisions and actions per question
  under "Needs you" (whatever state the task is in — a blocked task with
  an open action waits on the owner), and labelled tasks with no open
  question as "to convert" under "With lead". Before, a bare label read
  "1 owner decision" while the inbox had nothing to read.
- The derived stage (AB-4044, merged into this branch) follows the same
  rule: row 7 of the table in `docs/pipeline.md` no longer reads the
  label, so a labelled task with no open question keeps its own stage and
  only `needs_owner` is set (`derive` in
  `crates/autobahn-server/src/service/stage.rs`; test
  `a_needs_owner_label_without_a_question_keeps_the_stage`).
- autobahn-client's credentials task
  (`crates/autobahn-client/src/leads/mod.rs`, `credentials_preflight`)
  now carries an action asked with `applied_by: "client"` and explicit
  done/wont options, so a server older than `kind` (which ignores the
  unknown field) files a decision with the same answers instead of
  refusing an option-less call. The client applies an answer with a note
  saying it keeps checking, and withdraws an open question when a later
  check passes and it closes the task
  (`state::CredentialsTask.question`, serde-defaulted for old state
  files). A held task with no question (the ask failed after the task
  was opened, the owner answered `done` while the login still fails, or
  the state file is from a client before actions) is asked on again the
  next round, on the same task; a `wont` keeps its question and is not
  asked again (the second T2 review found that the failed ask and the
  older client's state file left only the needs-conversion count while no
  lead launched).
- The skills contract lives once, in "Owner questions" of
  `plugins/autobahn-skills/skills/lead-resume/references/unattended.md`;
  delegate, lead-resume, lead-suspend and research state the rule in a
  sentence and point there
  (`the_skills_state_the_needs_owner_contract` in
  `crates/autobahn-client/tests/skill.rs` checks the pointers and the
  reference's text; autobahn-skills 0.4.28 in both plugin.json files). A
  dated reminder takes no label: `blocked` with
  `blocked_on: "external"` (AB-3697, migration 0032) and the date in the
  body. Delegate step 4's contradiction ("leave it ready or in backlog
  with the label" beside "loses the label") is gone with the paragraph.
- AB-3697's `tasks.blocked_on` already gives the state-level
  person/machine distinction; this change adds only the question kind.

## Ruled out

- The applied note's first line as the action, with the label re-added by
  hand; and an `owner_action` field on `apply_answer`. Both leave the
  to-do without its own answer path, and the first also loses it to any
  later answer or withdrawal (the T2 review of the first attempt; see
  "Decisions"). Reopen only with a mechanism that survives both.
- Keeping a list (not a count) for unconverted tasks: the owner feedback
  that opened AB-3986 was exactly against reading such tasks. Reopen if
  leads leave debt standing long enough that someone needs the refs on
  the page rather than from `search_tasks` with `label: "needs-owner"`.

## Left to do

Known gaps, left on purpose:

- If `withdraw_question` fails while the credentials task closes, the
  action stays open on a done task: `open_questions` does not filter by
  task state, so it stays under "Waiting on you" until the owner ticks it
  off. It takes a withdrawal that fails after its retries and a close
  right after it that succeeds. The client could keep the task open for
  that round when the error is not a refusal (`is_refusal`,
  `crates/autobahn-client/src/tracker.rs`). Reopen if such leftovers are
  seen.
- A credentials task without a question that someone closes by hand while
  the login still fails: the server refuses the ask on a closed task each
  round, so the log has a warning and the inbox nothing until the login
  passes. Dropping the held task on a refusal would open a new one.
- `ActionRow` (`web/src/lib/ActionRow.svelte`) shows no option `detail`:
  the default done/wont options and the client's credentials action have
  none. Reopen when an asker gives actions options with details.
- A lead session that is attended clears an open question the owner
  answered in the session with `withdraw_question` or has the owner tick
  it off (lead-resume step 2 and "Owner questions"); nothing does that by
  itself.

## How to verify

`cargo test --locked --workspace` (the renderings and the question-once
rule: `inbox_shows_owner_questions` and `inbox_waiting_lists_open_actions`
in `crates/autobahn-server/tests/web.rs`; the badge:
`overview_badges_name_the_rule_behind_them`; the kind and defaults:
`an_action_is_one_line_with_the_default_answers` in
`crates/autobahn-server/tests/owner_questions.rs`; the client:
`crates/autobahn-client/src/leads/tests.rs`, credentials tests
(`a_failed_credentials_ask_is_retried_on_the_same_task`,
`a_credentials_task_from_an_older_client_is_asked_on`), and
`ask_owner_sends_the_kind` in `leads/server.rs`; the
contract: `the_skills_state_the_needs_owner_contract` in
`crates/autobahn-client/tests/skill.rs`); `bash scripts/ci-web.sh`
(`web/test/inbox.test.ts` "Inbox owner to-dos", `web/test/questions.test.ts`
"Waiting-on-you actions").
