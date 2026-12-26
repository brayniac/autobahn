---
status: shipped
opened: 2026-12-26
updated: 2026-12-26
task: AB-2529
branch: task/ab-2529
prs: []
commits: [cc09ce1, 6b2f234, 98841ae, 833c1c9]
---
# Owner questions: structured questions, the inbox and answer tokens

## Goal

An unattended lead cannot use AskUserQuestion, so it files its question for
the owner on a task; the owner answers it in the server's web inbox, and the
answer wakes a lead. Until now a question was free text in a task body under
a `needs-owner` label, which the inbox could not show as choices and a lead
could not read reliably. Design: AB project doc `design/lead-sessions-in-tmux`
(version 8), section 6 ("The question format", "The inbox"), section 4 (the
client-applied "keeps dying" question) and the decided Q9 (a) (section 11).

## What changed

- Migration `crates/autobahn-server/migrations/0029_owner_questions.sql`:
  table `owner_questions`, column `tokens.kind`.
- `crates/autobahn-server/src/service/questions.rs`: validation, `ask_owner`,
  `get_question`, `answer_question`, `apply_answer`, `withdraw_question`, the
  inbox reads. MCP tools in `src/mcp.rs`, routes in `src/api.rs`. `get_task`
  returns `questions` (`model::TaskDetail`, `brief::TaskView`). Commit
  cc09ce1.
- `service/lead_demand.rs`: reason `owner_answered` (with `question`), and
  `client_questions`. Commit cc09ce1.
- Answer tokens: `Service::create_answer_token` and `authenticate` in
  `service/auth.rs`, `Actor::answer_only` and `refuse_answer_only` in
  `model.rs`, the gate in `api.rs`'s `authenticate` and `Mcp::call_tool`,
  `token-create --answer` in `main.rs`. Commit cc09ce1.
- Web UI: `InboxData.questions` and `unstructured` (`src/web/app.rs`,
  `inbox_data` in `src/web/mod.rs`), `/inbox/token`, the questions on
  `templates/web/task.html`; `web/src/lib/QuestionCard.svelte`,
  `web/src/lib/answer.ts`, `web/src/pages/InboxToken.svelte`, the Questions
  section of `web/src/pages/Inbox.svelte`; `web-dist/` rebuilt. Commit
  6b2f234.
- `catch_up` reports the four `owner_*` events (`service/attention.rs`).
  Commit 833c1c9.
- Tests: `tests/owner_questions.rs` (state machine, validation, idempotent
  ask, label, agent refused, demand until applied, client-applied
  questions, rename, MCP and HTTP with the answer token), `tests/web.rs`
  (`inbox_shows_owner_questions`, `/inbox/token` in the GET-only and CSP
  page lists), `tests/cli.rs` (`token_create_answer_issues_an_answer_token`),
  the rollback steps in `tests/memory_schema.rs`, and
  `web/test/questions.test.ts`. Commit 98841ae.

## Decisions

- The public id `<task ref>#q<n>` is computed when read, from the task's
  current reference and a per-task `number`; the row's `id` is a uuid.
  Reason: the design names `id = <task ref>#q<n>`, but a stored reference
  goes stale on a project rename or merge, and lookups resolve the reference
  through `find_task`, which follows renames and merge aliases. Pinned by
  `a_question_follows_a_project_rename`. Reopen if a caller needs the id
  stable across a rename.
- Withdrawal gets its own columns (`withdrawn_by`, `withdrawn_note`,
  `withdrawn_at`), which the design's column list lacks, so a withdrawal
  keeps its reason and actor.
- `ask_owner` idempotency matches the trimmed question text against open
  questions on the task only. A withdrawn or answered question with the
  same text does not stop a new one. The design says "while one is open".
- The `needs-owner` label is added and removed directly in `task_labels`,
  recorded in the question's event (`label_added`, `label_removed`), and
  does not move `tasks.updated_at`. Reason: `review` and `ready_dispatch`
  read `updated_at` as their `since`, and an answer should not reset them.
  A withdrawal that leaves no open question removes the label too, as an
  answer does.
- "other" is a reserved answer, not an option id: an option named `other`
  is refused, so the answer is never ambiguous.
- `answer_question` refuses an agent actor and any job token (Forbidden).
  An answer token is always a human actor's (checked in `authenticate`).
- `apply_answer` for a client-applied question compares the `client`
  argument with the stored `client_id`, whatever the actor. A lead-applied
  question asked with a `client` is applied without one. Until AB-2531 the
  client id is checked for form only, as `lead_demand` does.
- `client_questions` holds the client's open questions as well as the
  answered ones, so the client sees that its question is still waiting.
- The answer token is a `tokens.kind` value rather than a role: a role
  belongs to the actor, and the person's own actor must keep its full
  tokens. It is gated in the same two places as the role token
  (`ROLE_TOKEN_TOOLS`): `Mcp::call_tool` (`ANSWER_TOKEN_TOOLS`) and the
  bearer middleware (`answer_token_route`). "The reads the inbox needs" are
  `whoami` / `GET /api/me` (the token page's check) and
  `get_question` / `GET /api/questions/{id}`; the inbox page itself is read
  through the unauthenticated UI.
- The question, context and option detail are rendered to HTML by the
  server (`markdown::render`, which escapes raw HTML) and inserted with
  `{@html}` in `QuestionCard.svelte`; `web/test/markdown.test.ts` now allows
  those three expressions there.
- The answer form uses a button and `fetch`, not a `<form>`, so the CSP's
  `form-action 'none'` stays.

## Ruled out

- Routing the answer through the UI router (a POST on `/inbox`): the design
  keeps the UI GET-only and unauthenticated, and the bearer layer already
  records the person.
- A cookie for the answer token: it would need CSRF protection; a bearer
  header from `localStorage` does not (design Q9).

## Verification

`cargo test -p autobahn-server` passes. `bash scripts/ci-web.sh` (eslint,
prettier, svelte-check, vitest, build compared with the committed
`web-dist/`) passes with Node 26.15.0.

## Left to do

- AB-2530: notifications for a new question.
- AB-2531: the client registry; `client` then names a registered client.
- AB-2512: the skills file questions with `ask_owner` in unattended mode
  and apply answered ones.
- `token-list` does not mark answer tokens; its label is the only hint.
