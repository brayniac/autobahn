---
status: shipped
opened: 2027-01-01
updated: 2027-01-01
task: AB-5906
branch: task/ab-5906
prs: []
---
# Accept and Decline of a proposed task from the web UI

## Goal

The inbox listed proposed tasks but the owner could not act on them there;
on 2026-12-31 they had an agent call `accept_task` over MCP for two of them
(AB-5906). Add Accept and Decline on each proposed task of `/inbox` and on
a proposed task's own page, for a signed-in person whose actor has
`can_accept`, using the same service functions as the MCP tools, and the
CSRF and session handling of the owner-question answer path (AB-3948,
[the inbox entry](2027-01-01-inbox-owner-queue-and-leads-page.md)).

## What shipped

- `crates/autobahn-server/src/api.rs`: `POST /api/tasks/{ref}/accept`
  (`updated_at`, optional `state`, `priority`) calls
  `Service::accept_task`; `POST /api/tasks/{ref}/decline` (`updated_at`,
  `reason`) calls `Service::update_task` with `TaskPatch::decline`. In
  `authenticate`, `intake_route` lets these two routes through only for an
  actor with the new `Actor::web_session`, which `session_actor` sets; any
  bearer token gets 403 ("takes a web sign-in session"). A `Conflict`
  answers 409 with `{"error", "task"}`, the task as it is now.
- `crates/autobahn-server/src/service/tasks.rs`: `TaskPatch::decline` and
  `Decline`. Inside `update_task`'s transaction, after the existing gate
  checks, it refuses a task that is not proposed, one already declined,
  and one whose `updated_at` second differs from the one read (`check_read`, now shared with
  `accept_task`, as is `read_updated_at`), and records the reason as a
  `progress` event (`{"note": reason}`) just before the update and its
  `task_updated` event. The reason must be one non-empty line.
- `crates/autobahn-server/src/web/mod.rs`: `auth_view` is async and sets
  `SignedIn::can_accept` from `may_accept` (the human actor's `can_accept`
  and not held); `InboxItem` gains `updated_at`. The task page gets
  `intake` (the `updated_at` to send) only for a proposed, open task and a
  signed-in actor that may accept; `templates/web/task.html` then renders
  `#intake-app` and links `TASK_INTAKE_JS_PATH`.
- `crates/autobahn-server/build.rs`: finds `assets/task-intake-*.js` and
  writes `TASK_INTAKE_JS_PATH`, as it does the theme.
- `web/src/lib/intake.ts`, `web/src/lib/IntakeControls.svelte` (state,
  priority, Accept; reason, Decline; the refusal with the current task, whose
  `updated_at` the next try sends; buttons gone once the task is no longer
  proposed; the session-ended line), `web/src/task-intake.ts` (a vite entry
  that mounts the controls on the askama task page), `Inbox.svelte` (a
  closed "Accept or decline" box in a last cell when `auth.can_accept`; the
  tool line stays for everyone else), `.intake` rules in `theme.css`, since
  the askama page links only the theme.
- Tests: `crates/autobahn-server/tests/web_login.rs`
  `a_signed_in_owner_accepts_and_declines_from_the_web`,
  `a_stale_updated_at_is_refused_with_the_current_task`,
  `only_a_signed_in_session_that_may_accept_uses_the_endpoint` (a person's
  full token, an agent token, an answer token, a role token and a job token
  get 403 and no controls; no cookie 401; no or a foreign Origin 403; an
  actor with `can_accept` off, and a held one, get no controls and the
  service's refusal; nothing written),
  `the_task_page_shows_the_controls_only_to_an_owner_who_may_accept`,
  `the_mcp_and_web_paths_record_identical_events` (a real MCP client calls
  `accept_task`, and `log_progress` then `update_task` canceled; the web
  routes do the same to twin tasks; the event kinds, actors and data are
  equal). `web/test/intake.test.ts`. The `auth` expectations of two
  existing sign-in tests gained `can_accept`.
- Docs: `docs/design.md` "Intake gate" (new bullet, closing paragraph),
  "Web sign-in sessions", the web UI security bullets and the `/inbox` and
  `/t/{KEY-N}` rows; README's pages table and the UI's writes.

## Verification

`cargo test -p autobahn-server --no-fail-fast`: every test binary passed,
0 failed (`web_login` 23 passed, the 5 new ones among them).
`npm run ci` in `web/`: eslint, prettier and svelte-check clean, vitest 336
passed, "web-dist matches the source". `cargo test --workspace --exclude
researcher --no-fail-fast`: every autobahn-server and autobahn-types test
passed; three autobahn-client tests failed at a load average of about 82
(`a_launch_at_the_floor_holds_the_next_for_the_settle_time`,
`extend_job_just_before_the_idle_deadline_keeps_the_worker`,
`gc_runs_no_filter_of_a_sandboxed_clone_outside_its_sandbox`, the last
still `Running` at its 60 s wait) and each passed when run again alone;
this change touches no autobahn-client file. `.autobahn/pre-handoff`: ok.
Disabling the session-only check in `authenticate` made
`only_a_signed_in_session_that_may_accept_uses_the_endpoint` fail.

## Decisions

- The decline's checks and its note live in `update_task`, behind
  `TaskPatch::decline`, not in the handler or a new service function. The
  task asks for the same service function as `update_task`, with no second
  gate. A handler that wrote the note with `log_progress` and then called
  `update_task` would leave a note with no decline whenever `update_task`
  refused (no `can_accept`, held, a lease), and could cancel a task that was
  accepted between its read and its write. In one transaction the
  permission checks run before anything is written, and the
  proposed-and-unchanged checks see the same row as the write. Reopen if
  the MCP `update_task` should gain `updated_at` or a note itself; the
  2026-12 flag design weighed and declined that (`docs/design.md`,
  "Answering a flag").
- The note is a `progress` event just before `task_updated`, because that
  is where a lead's decline records its reason today, and the research tool
  reads the newest progress note at or before the decline. The web decline
  adds no `not-relevant` label: research flags are not on these controls.
- Only a session may use the routes. Every token has the MCP tools, with
  the same gate; letting a person's full bearer token in would widen the
  JSON API's write surface for no UI need, and an answer token must stay
  answer-only. `Actor::web_session` marks the session; `answer_only` stays
  set on it, so every other route treats a session as before.
- Who sees the controls is decided on the server (`may_accept`) and
  checked again by the service on each request; the page's decision is
  only presentation.
- The task page stays askama and gets one small script entry rather than a
  form post: a form would need `form-action` relaxed in the CSP, which the
  research portal entries kept as is
  ([design](2026-12-16-research-portal-design.md)), and would not share the
  answer path's Origin-checked `fetch`.
- The inbox's "Research flags" table was left without copy: it is a count
  per project linking to the board, with no control that looks actionable.

## Ruled out

- A new `decline_task` service function: it would be a second
  implementation of the decline gate. Reopen if `update_task` grows other
  single-purpose patches and a split reads better.

## Left to do

- The header of every page still says "read-only" (`Layout.svelte`,
  `templates/web/base.html`), as it did with the answer path.
