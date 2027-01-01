---
status: shipped
opened: 2027-01-01
updated: 2027-01-01
task: AB-4429
branch: task/ab-4429
prs: []
---
# The inbox as the owner's queue, and a /leads page

## Goal

Task W3 of `docs/web-ui-redesign.md` section 7: section 4.3 items 1 and
3-6, the disabled flag of item 2, and section 4.4. The owner answered Q1
of AB-3999 `move-leads` on 2026-12-29, so the Leads section leaves
`/inbox` for a new `/leads` page, which also lists the clients. AB-3986
(#327) owns the "Waiting on you" rendering, its intro and the
needs-conversion line; this change leaves those three alone.

## What shipped

- `web/src/pages/Inbox.svelte`: no intro paragraphs. One state line per
  answering mode of section 4.3's table, above the first question card or, with
  no question, above "Waiting on you"; with neither, only the signed-in line
  with its `Sign out`, above `None.`. In the two "Answering is off" modes
  `QuestionCard` and `ActionRow` get `disabled` (new prop on both). The mode
  reads `data.auth` first and the stored token only in token mode, so a
  signed-in owner's forms are enabled whatever `localStorage` holds. It reads
  the token again on the window's `storage` event (another tab set or forgot it)
  and on `pageshow` (the back/forward cache). Alerts and failed notifications
  merge into "Problems", absent when both are empty; the notifications table
  keeps Project, Task, Failed, Error, with kind, about and attempts in the row's
  `title`. Proposed tasks read Task, Title, Project, By, Age, `view`, with the
  excerpt in the row's `title`, under the one line `Accept or decline with
  accept_task / update_task.` (shown only when there are proposed tasks). The
  research-flag count links to `?proposed=true`, with the title "N of the M
  listed there". Empty sections read `None.` (L8).
- `web/src/pages/InboxToken.svelte`: the three modes of item 6; in token
  mode the state line (`id="token-state"`), the form, then a closed
  `<details class="method">` "How to issue a token".
- `web/src/pages/Leads.svelte`, `web/leads.html`, `web/src/leads.ts`:
  one table per lead state (Needs a lead, Held, Expired, Off, Quiet) with
  Project, State badge, Holder, Expires, Demand, Oldest; then Clients with
  Client, Leads, Tags, Seen, State. `web/src/lib/Age.svelte` renders an
  age as `<time datetime title>` (L5). `Layout.svelte` links `/leads`.
- `crates/autobahn-server/src/web/mod.rs`: routes `/leads` and
  `/leads.json`, `leads_data` and `client_facts` (shared with the project
  page's Clients table). `app::LeadsData`, `LeadsClient`,
  `LeadsClientProject`; `InboxItem` gains `created_age`. `inbox.json`'s
  `leads` field is unchanged.
- Tests: `web/test/leads.test.ts`; `web/test/questions.test.ts`
  "Answering modes on the inbox (section 4.3)" (the four rows: line text,
  link target, question and action fieldsets enabled or disabled, a
  signed-in owner with and without a stored token; an empty queue; the
  token read again on `storage` and `pageshow`) and "The token page per
  mode"; `web/test/inbox.test.ts` updated for the new sections. The cases
  for `LeadStatus.svelte`'s texts moved from there to
  `web/test/project.test.ts`: only the project page still renders it.
  `crates/autobahn-server/tests/web.rs`:
  `leads_page_groups_projects_by_state_and_lists_clients` (order, ages,
  clients with per-project missing tags, a hidden project's client left
  out, `/leads.json` equal to the page's data, `inbox.json`'s `leads`
  equal to the page's rows), `leads_json_is_refused_for_a_disallowed_host`
  and `inbox_items_carry_the_age_of_the_proposed_task`;
  `/leads` joins `PAGES`, so the Host, CSP, no-writes, theme and
  scroll-box checks cover it.
- `web/src/lib/LeadStatus.svelte`: the `showProject` branch is gone; only
  the inbox used it.
- `docs/design.md`: the `/inbox` and `/inbox/token` rows, and new
  `/leads` and `/leads.json` rows. `README.md` lists `/leads` and
  describes the new inbox.

## Verification

`cargo test --locked -p autobahn-server`: every test binary passed, 0
failed, including the two new `/leads` tests. `bash scripts/ci-web.sh`:
eslint, prettier and svelte-check clean, vitest 298 passed, "web-dist
matches the source".

After the review's fixes and a merge of main: `cargo test --locked -p
autobahn-server --test web` 103 passed, 0 failed, 1 ignored;
`scripts/ci-web.sh` clean with vitest 306 passed. Each new test was seen
to fail with its fix, or the text it checks, undone.

## Decisions

- The Clients table is built from each shown project's `list_clients`,
  grouped by client id, rather than a new "all clients" query. It keeps a
  hidden project's clients and requirements out the way every other page
  does (through `Hidden`), and needs no new service SQL. A client that
  lists no shown project does not appear; it cannot lead anything the UI
  shows. Reopen if the owner wants to see clients registered with no lead
  projects.
- "missing" is per project on `/leads` (`missing os:macos for WEB`, the
  project dropped when the client leads one project), because a client
  leads several projects with different `lead.requires`.
- The "stale" reading was checked against the code as the design asked:
  `stale` is `!alive`, and `alive` is seen within `CLIENT_ALIVE_MINUTES`
  (5, `crates/autobahn-server/src/service/clients.rs`);
  `sweep_stale_clients` deletes after `CLIENT_RETENTION_DAYS` (30). So a
  client seen 9 minutes ago is correctly stale. The rule is now the State
  cell's `title`, from `alive_minutes` and `retention_days` in the data,
  so it cannot drift from the constants.
- Holder shows the holder actor; the session and the client id go in the
  `title`. The client id in a lease is a uuid, not a readable name.
- With neither a question nor an action, the inbox shows the state line
  only to a signed-in owner. The two "Answering is off" lines say whether
  answering works, and there is nothing to answer; but the signed-in line
  carries `Sign out`, and in sign-in mode nothing in the UI links to
  `/inbox/token`, the only other page with that button. An earlier version
  of this change showed no line at all there, which left an owner with an
  empty queue no way to sign out.
- The forms are disabled without a token, so the page must notice a token
  set after it loaded: "Set one." may be opened in a new tab. Hence the
  `storage` and `pageshow` listeners. Before this change the form was
  always enabled and read the token when it was submitted.
- The proposed task's ref is plain text and `view` is the link, as item 4
  lists them.

## Ruled out

- Keeping `LeadStatus.svelte` rows on `/leads`: they are a sentence per
  project, against L2's row-per-item table. It stays for the project
  page's own lead line until W7. Reopen if W7 drops it there.

## Left to do

- W7 removes the Clients table from the project pages (section 7), now
  that `/leads` shows them.
- The Demand cell stays text until `?stage=` exists (section 4.4 item 1).
