---
status: shipped
opened: 2027-01-01
updated: 2027-01-01
task: AB-4449
branch: task/ab-4449
prs: []
---
# The credentials task's question: asked, withdrawn, and lost replies

## Goal

Close three gaps that the last review of AB-3986 (PR #327) left in
`credentials_preflight` (`crates/autobahn-client/src/leads/mod.rs`), listed
in "Left to do" of [the needs-owner entry](2026-12-29-needs-owner-todo.md):
a task closed by hand is never replaced, a failed withdrawal leaves an
action open on a done task, and replies lost after the server applied a
call.

## Decisions

- **A refused ask drops the held task.** When `ask_owner` is refused
  (`is_refusal`, `crates/autobahn-client/src/tracker.rs`: the server
  answered with a tool error), the client clears its credentials task, so
  the next round calls `owner_task` again. The server refuses an ask on a
  done or canceled task (`ask_owner` in
  `crates/autobahn-server/src/service/questions.rs`, "ask on an open
  task"), so a task closed by hand is replaced by a new one. For a refusal
  on an open task (a token without the right), `owner_task`
  (`leads/server.rs`) finds the same task: it calls `search_tasks` with the
  title and `open_only`, which the server turns into an FTS match of every
  word and `state NOT IN ('done', 'canceled')` (`task_query` in
  `crates/autobahn-server/src/service/tasks.rs`), and takes the exact title.
  So such a refusal costs a search each round and opens one task. Tests:
  `a_credentials_task_closed_by_hand_is_replaced` (fails without the fix:
  11 asks on AB-99, one task) and
  `an_ask_refused_on_an_open_task_leaves_one_task`.
- **A 401 keeps the task.** A refused token is an HTTP error, not a
  `ToolError`, so `is_refusal` is false for it; the check also excludes
  `is_unauthorized` so the rule does not rest on that. Test:
  `an_ask_with_a_refused_token_keeps_the_task`.
- **A withdrawal with no answer keeps the task open.** When the login
  passes, a `withdraw_question` error that is not a refusal returns for
  the round, as a failed close already did, and the next round withdraws
  and then closes. A refusal (the answer is already applied or the
  question withdrawn) still closes the task. Tests:
  `a_failed_credentials_withdrawal_keeps_the_task_open` (fails without
  the fix: the task closes with the action open) and
  `a_refused_credentials_withdrawal_still_closes_the_task`.
- The test server (`leads/tests.rs`) now keeps its owner tasks with title
  and state, reuses an open one by title as the real server does, and
  refuses an ask on a closed task; the first task is still `AB-99`.

## Ruled out

- **Fixing the lost replies in this change (item 3).** Two cases, found
  by reading, neither seen:
  - `apply_answer` is applied on the server but the client sees a
    failure: the question is then no longer in `client_questions` (it
    lists only open or answered, not applied, questions), so
    `apply_credentials_answer` returns early and a `done` is never asked
    again while the login fails. Telling that apart from a `wont`, which
    keeps its question on purpose and is also absent from
    `client_questions` once applied, needs the answer recorded in the
    state file before the call: a new field in `state::CredentialsTask`.
  - `ask_owner` is applied but the client sees a failure, and the login
    passes before the next round asks again: the client holds no question
    id, so the close leaves that action open. The next round's ask would
    find it (`ask_owner` returns the open question with the same text and
    kind), but a pass that comes first skips it. A fix needs the server to
    withdraw a client's open questions when their task closes, or the
    client to look them up by task.
  Both need a reply lost after the server committed the call, and the
  tracker retries a call with no answer first. The lead asked for a small
  change in a file that AB-4676 and AB-5863 edit next. Reopen if either is
  seen (an open action on a done credentials task, or a `done` that is
  not asked again), or when the server withdraws a task's open questions
  as it closes.

## Left to do

- Item 3 above, on its reopen condition.

## How to verify

`cargo test --locked -p autobahn-client --lib -- leads` (the five tests
above and the earlier credentials tests).
