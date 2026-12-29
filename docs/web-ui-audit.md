# Web UI audit: density, hierarchy and affordances

Audit for AB-3999, 2026-12-29. The redesign it feeds is
`docs/web-ui-redesign.md`; the journal entry is
`docs/journal/2026-12-29-web-ui-redesign.md`.

The owner's complaint, verbatim intent (2026-12-29): the web UI is "pretty
clunky... a lot of expository text and presents information in weird ways
where there feels like there's a lot of nothing. It's hard to parse
at-a-glance and many interactions have strange (or are lacking) affordances
to make them obvious."

## Method

Every judgement below was made against rendered pages, not source alone:

1. `cargo run -p autobahn-server --example seed_ui_fixture -- ui-fixture.db`
   seeds a database through the public service calls with generic data at a
   realistic volume: project NOVA with ~150 open tasks (71 backlog, 26
   ready, 8 in progress with live leases, 12 in review with attempts and
   mixed verdicts, 10 blocked of which 3 are parked experiments with
   `autobahn-park:` lines), 18 proposed tasks, 7 research flags, 4 open and
   4 answered owner questions, a held lead lease with recorded lead usage, a
   failed push notification, docs and 45 days of event history; plus MILO
   (small, "Needs you") and ZEPH (quiet). The example is committed
   (`crates/autobahn-server/examples/seed_ui_fixture.rs`). Two seeded
   states do not survive `serve`'s startup, which sweeps expired leases and
   re-runs the lead-alert check: a ninth claimed task, whose 30-minute
   lease has run out, is served as ready with a `lease_expired` event; and
   the lead alert the seed raises (for NOVA, before any client registered)
   is cleared because the seeded lead lease is held, so the served inbox
   shows "No alerts.".
2. `autobahn-server --db ui-fixture.db serve` and reading every routed page
   (`crates/autobahn-server/src/web/mod.rs` `router()`): `/`, `/inbox`,
   `/inbox/token`, `/activity`, `/p/{key}`, `/p/{key}/about`, `/t/{ref}`,
   `/d/{project}/{path}`, `/usage`, and the error page. Each page's `.json`
   twin (and `/heatmaps.json`, `/p/{key}/usage.json`) is its data, read
   with the page. `/api/oidc/login`, `/api/oidc/callback` and `/api/logout`
   (AB-3948, #316) are routed only with `serve --config`. The callback
   answers with a small success or failure page, and login with a failure
   page when the provider cannot be reached; neither was audited. The
   fixture runs without sign-in, so
   the inbox and token pages were read in token mode, and their sign-in
   modes from `Inbox.svelte` and `InboxToken.svelte`. The askama pages
   (`/t/{ref}`, errors) were read as served HTML; the Svelte pages were
   rendered with `@testing-library/svelte` against the JSON the server
   embeds, which is byte-identical to what the browser renders.
   `/research*` pages need a live `researcher serve` and were audited from
   their templates only; they are the newest pages and already follow most
   of the conventions proposed here, so they rank last.

Word counts of "words that are not data" count the fixed prose a page always
shows (section intros, method notes, footers), not values, titles, labels or
headings.

Findings are ranked within each page: the first finding is the one most
worth fixing. Each cites the current rendering, why it fails, and the fix;
the fixes are specified precisely in `docs/web-ui-redesign.md` (cited as
"redesign §N").

## The three failure patterns

Most findings below are instances of three patterns, so they are named once:

- **P1 — method prose on data pages.** Fixed explanatory paragraphs render
  on every load: the overview ends in ~145 words explaining heatmaps and
  cost accounting; the inbox opens its sections with 17-37 words of
  instructions each (157 words over six intros); `/usage` opens with the
  same two accounting paragraphs the overview ends with. The text never
  changes, so after the first read it is pure noise the eye must skip —
  the literal "a lot of nothing". Fix: redesign §3 rule L3 (method prose
  collapses into a `<details>`; instructions appear only at the point of
  action).
- **P2 — counts and states the reader cannot act on.** Numbers and labels
  that answer "what next?" are plain text: the overview's per-state counts,
  its badge whose reason is hover-only, the board's column counts (the
  heading is text, only "+N more" links). Fix: redesign §3 rule L4 (a count
  links to the list it counts; a badge carries its reason inline).
- **P3 — machine timestamps and machine payloads.** `2026-12-29T09:26:01Z`
  where "9 min ago" belongs (inbox Created, activity When, task page dates,
  handoff headings — `ts::fmt` in `src/web/mod.rs`), and raw event JSON as
  the main Detail/Data cell on `/activity`, `/p/{key}` Recent activity and
  `/t/{ref}` History. The server already proves it can do better: handoff
  events render a title and "Left to do", and `rel_age` exists for
  exactly this. Fix: redesign §3 rules L5-L6.

## `/` — projects overview

The page's question: **"Is anything waiting on me, and is the fleet
moving?"** The projects table answers it in its first two columns; the rest
of the page does not.

1. **The bottom half of the landing page is three year-wide heatmaps plus
   ~145 words of method prose.** Rendered: after a 3-row projects table,
   "Activity, completions and spend" shows three 365-day heatmaps (each
   ~900px wide, mostly empty squares), then "Each square is one UTC day over
   the last 365 days. Activity: events recorded about the project ... (56
   words)", "Across every project listed above. cost_usd is notional ... (43
   words)", "Not counted: lead sessions before server 0.1.20 ... (44
   words)", "Data as JSON: /overview.json?days=30.". Why it fails: the
   owner's question is answered by the table; everything below is
   retrospective analytics with its methodology inlined (P1), and on a young
   or quiet database the heatmaps are literal nothing. The fix: move the
   heatmap trio to `/usage` where spend analysis lives; if a pulse is wanted
   on `/`, one compact 90-day strip; all method prose into one `<details>
   How these numbers are counted` (redesign §4.1).
2. **State counts are dead text.** Rendered: `Backlog 71 · Ready 26 · In
   progress 8 · Review 12 · Blocked 10 · Proposed 18 · Research flags 7 ·
   Attention 29` per row, none clickable. Why it fails: the obvious next
   action on "Review 12" is to see the 12; the reader must click the
   project, scroll to the board, find the column (P2). The fix: each count
   links to the filtered view that shows exactly those tasks
   (`/p/NOVA?state=review`; redesign §4.1, rule L4). Proposed and Research
   flags have no such view: the board's `?proposed=true` lists both kinds
   together (25 on NOVA, against cells of 18 and 7), so the redesign
   replaces the two columns with one Inbox count of both that links there.
   The per-state links are prototyped in this change
   (`web/src/pages/Overview.svelte`); the two columns stay text until W2.
3. **The badge hides its reason behind hover.** Rendered: `Needs you` with
   `title="4 owner decisions, 18 proposed"`. Why it fails: the reason is the
   actionable part and hover does not exist on touch; "Needs you" alone
   forces a click to find out what needs you (P2). The fix: show the reason
   inline beside the badge — `Needs you — 4 owner decisions, 18 proposed` —
   and link it to the inbox (which has no project filter and needs none;
   redesign §4.1, §5).
4. **Eleven columns flatten the hierarchy.** Why it fails: Backlog, Ready
   and Blocked counts have equal visual weight with Attention and Review,
   but the owner reads left-to-right for "do I act?"; the two-second answer
   drowns in six numbers that rarely matter (the board exists for them). The
   fix: order and group columns by the page's question — Needs you
   (badge+reason), moving now (in progress/review), then a single "open"
   count; the full per-state split stays on the project page (redesign
   §4.1). The fleet `/pipeline` page (`docs/pipeline.md` task 4) may
   replace this table's reading (owner question Q2); this fix must not
   fight it, so the overview change is limited to links and columns.
5. **"Recent memory activations" outranks nothing above it.** Rendered: a
   six-column table with its own 17-word intro, shown whenever an activation
   happened in 14 days. Why it fails: it is an audit log, not an owner
   decision, yet it sits between the projects table and the heatmaps. The
   fix: move it to `/activity` (or behind a link), keep the overview to its
   question (redesign §4.1).
6. **The spend column mixes value and audit.** Rendered: `153.70 (47/84)`.
   Why it fails: the parenthetical is record coverage ("47 of 84 records
   have a cost"), unlabelled and meaningless without the Usage page's
   legend. The fix: show `$153.70`, move coverage to the title attribute and
   to `/usage` (redesign §4.1).

## `/inbox` — questions, alerts, leads, proposed, flags

The page's question: **"What must I decide or unblock, right now?"** The
open questions answer it; the other five sections are a different page's
material interleaved with it.

1. **157 words of standing instructions.** Every section opens with muted
   prose that never changes: "Owner questions from leads, newest first.
   Answering needs an answer token in this browser: set it on the token
   page." (20 words), "Projects that need a lead while no client that can
   lead them is alive. Start or fix a client, change the project's lead
   requires, or turn its automatic lead off. An alert clears itself." (34),
   the Leads ordering explanation (37), "Push notifications that failed
   after their last retry in the last week. The questions are still open
   above; check the server's --notify-command or --notify-url." (24),
   "Proposed tasks, newest first, research flags counted below. Accept one
   with the accept_task MCP tool; decline it by setting its state to
   canceled with update_task." (25), "Open research flags per project. List
   them with search_tasks and proposed true, or on the project's board."
   (17). The Alerts intro renders only while an alert is open (on the
   served fixture the section reads "No alerts.", see §Method); the
   Unstructured section's 15-word intro is AB-3986's to replace. With
   sign-in configured the questions intro drops its token sentence (14
   words). Why it fails: this is the archetype of the owner's complaint (P1);
   the reader scans past the same six paragraphs on every visit to reach
   the data. The fix: delete them. Where the content is an instruction for
   an action the page cannot do (accept_task, update_task), one short line
   at the point of need or in the empty state; where it explains ordering,
   the ordering should be visible instead (grouped headings), not described
   (redesign §4.3).
2. **Whether answering works surfaces as prose or as a failure, not as
   state.** Answering has three modes since sign-in (AB-3948, #316): signed
   in (the session cookie answers; any stored token is deleted), sign-in
   configured but signed out, and token mode (no `--config`; a token in
   `localStorage` answers). Rendered in token mode: the questions intro
   names the token page, and QuestionCard's submit fails with "No answer
   token in this browser: set one on the token page." when none is stored.
   Signed out, the page shows "Sign in to answer." and the submit fails
   with "Not signed in: sign in to answer.". Signed in, it shows "Signed in
   as … Sign out" — the one mode that already states itself. Why it fails:
   in the two modes where answering cannot work, the forms look usable
   and the precondition is found by reading or by failing (missing
   affordance). The fix: one state line per mode above the first question,
   with the forms disabled exactly when answering cannot work (signed out;
   token mode without a token) and never for a signed-in owner, whatever
   `localStorage` holds (redesign §4.3's mode table).
3. **Five sections of unlike content share one page with no order of
   urgency.** Rendered order: Questions, Alerts, Leads, Failed
   notifications, Proposed tasks, Research flags — the lead-ops status
   (Leads, every project, even "No lead and no demand" rows) sits between
   the owner's decisions and the owner's intake. Why it fails: the page
   interleaves "decide" (questions, proposed) with "operate" (alerts, leads,
   notifications); at-a-glance triage is impossible when quiet operational
   rows pad the middle (the "lot of nothing"). The fix: the inbox keeps only
   what the owner acts on — questions, owner to-dos (AB-3986), proposed
   intake, and problems (alerts, failed notifications, which are rare and
   collapse to nothing when empty); the Leads board moves to its own page
   (`/leads`), linked from the nav and from the alert rows (redesign §4.3,
   §4.4).
4. **The proposed-tasks table buries triage under an absolute timestamp and
   a body excerpt.** Rendered row: `NOVA-196 · NOVA · Measure the cold start
   of the catalog sync (proposal) · dana/scout · 2026-12-28T19:34:01Z ·
   Spotted while reading the code; cheap to do now.` Why it fails: Created
   is a 20-character machine string (P3) where "13 h ago" belongs; with 18
   rows the excerpt column makes every row two lines deep while the decision
   needs title + age + source; there is no accept/decline affordance at all,
   only the (removed) intro prose naming MCP tools. The fix: `rel_age` with
   the absolute in `title` (the page already does this for flags' "Oldest"),
   excerpt behind the row (title attribute or expandable), and an explicit
   "how to act" affordance: until the UI can write, each row links to the
   task page where the body and the accept instruction live (redesign
   §4.3).
5. **The LeadStatus row is a run-on sentence.** Rendered: "Lead held by
   dana/claude-code, session lead-session-02, client mac-studio-1; claimed 9
   min ago, renewed 9 min ago, expires in 20 min — 12 reviews, 4 answered
   questions, oldest 3 d ago". Why it fails: eight facts in one prose line;
   the scannable facts (state, demand, expiry) are undifferentiated from
   forensics (session id, claim/renew times) that belong on hover or a
   detail view. The fix: a table of leads — Project · State · Holder ·
   Expires · Demand — with session/claim detail in `title` (redesign §4.4).

## `/p/{key}` — project page

The page's question: **"Where does this project's work stand?"** AB-3996
(`docs/pipeline.md`, merged in #310) answers it with the stage view, which
the owner chose as the default project page on 2026-12-29 (AB-4045 builds
it; the board stays under `?view=board`); this audit therefore marks what
the stage view must not repeat, and what to fix in the sections that
remain around it.

1. **The page is six stacked pages.** Rendered order: Lead (status row,
   settings line, clients table), Board (6 columns x 20 cards), Workstreams,
   Usage (period links, two method paragraphs, a chart, three tables, three
   heatmaps, another method paragraph), Recent activity (20 raw-JSON rows),
   Docs. On the seeded NOVA it is ~36,000 characters of text. Why it fails:
   "where does work stand" is answered by the board section alone; lead
   detail, spend analytics, raw events and the doc list each answer a
   different, rarer question, and they push each other off-screen. The fix:
   the stage view (AB-4045) becomes the page; Lead compresses to one
   status line linking to `/leads`; Usage compresses to one line (30-day
   total) linking to `/usage?project=KEY`; Recent activity
   compresses to the last 5 humanized events linking to
   `/activity?project=KEY`; Workstreams and Docs stay as the small tables
   they already are (redesign §4.2).
2. **The Inbox column makes proposals look like work.** Rendered: the first
   board column is `Inbox (25)` — 20 cards each carrying `P2`, `proposed`,
   `held created by dana/scout`, before Backlog. Why it fails: priority on
   an unaccepted proposal is noise (nobody set it); 25 identical "held
   created by" lines repeat what the column already says; intake crowds out
   the actual pipeline. The fix: AB-3996 stages it as `inbox` in the strip;
   within this page, the column should render proposals as one-line rows
   (ref, title, age) and say "proposed by scout" once in the column header
   when one source filed them all (redesign §4.2).
3. **A blocked card does not say what it waits on.** Rendered: `NOVA-156 P2
   Payments Measure allocator 0 against the baseline experiment` under
   `Blocked (10)` — the park lines, `blocked_on`, and the open question that
   caused the block are invisible. Why it fails: "Blocked" is the column the
   owner scans to unblock things, and the one fact needed (on whom?) is
   absent; the parked experiment reads as stuck when it is measuring
   (AB-3996's motivating symptom). The fix is AB-3996's `stage_detail`
   ("waiting on experiment exp-7000", "question #q1 open 32 h"), shown by
   the stage view; the redesign defers it to AB-4045 (redesign §4.2) and
   files nothing for the board's cards.
4. **Clients table renders operational plumbing for a healthy state.**
   Rendered: `mac-studio · lead, os:macos, worker:claude · (facts empty) · 9
   min ago · stale`. Why it fails: tags and facts are matching inputs for
   dispatch, not owner reading; "stale" beside a 9-minute last-seen reads as
   a contradiction without the staleness rule. The fix: one line — "1 client
   (mac-studio), seen 9 min ago" — red only when the project needs a lead
   and no capable client is alive; the full table moves to `/leads`
   (redesign §4.2, §4.4). The "stale"-at-9-minutes reading needs a check
   against `sweep_stale_clients`' threshold when building `/leads`.
5. **The usage section duplicates `/usage` wholesale** — same two method
   paragraphs (P1), same three tables, plus three year-wide heatmaps for one
   project. Why it fails: everything here is reachable, with the same
   rendering, from the Usage nav tab; its length makes Recent activity and
   Docs unreachable without a long scroll. The fix: redesign §4.2 (one
   line + link); `/usage` gains the per-project drill-down it already
   half-supports (`/p/{key}/usage.json` exists).
6. **Filter affordances are asymmetric.** Rendered: filtering by workstream
   requires knowing to click a workstream chip on a card; the active filter
   then renders as `Workstream: payments ✕` — a link whose text is the
   *clear* action. Filtering by state requires hand-editing `?state=` or
   the "+N more" link; and `?proposed=true` combined with `?ws=` or
   `?state=` renders no columns and no note. Why it fails: discoverable in
   one direction only (P2), and one combination fails silently; the
   research pages already show the house pattern (a visible filter form).
   The fix: a small filter row above the board — workstream select and
   state select submitting as a plain GET, as `Research.svelte` does, with
   an `Inbox only` link for `?proposed=true` — and a note for the
   combination the board cannot show (redesign §4.2 items 2-3).

## `/t/{ref}` — task page

The page's question: **"What is this task and what has happened on it?"**
It is structurally the best page (sections in reading order, tables for
attempts), but every fact wears its machine form.

1. **Every date is a machine timestamp.** Rendered: `Created by dana,
   2026-12-26T07:44:01Z`, `Updated 2026-12-26T08:44:01Z`, handoff heading
   `2026-12-26T20:44:01Z · dana/pi`, attempts column `2026-12-26T20:44:01Z`,
   question "asked by dana/claude-code, 2026-12-28T01:34:01Z". Why it fails:
   P3 — the reader subtracts dates in their head on every row; `rel_age`
   exists and its doc comment says other pages should call it
   (`src/web/mod.rs`). The fix: relative ages in `<time datetime>` with
   the absolute in `title`, everywhere a time renders (redesign §3 rule
   L5). Prototyped in this change for every time on the page, History's
   When column included (`templates/web/task.html`).
2. **History is raw event JSON.** Rendered (before this change's ages):
   `2026-12-26T20:44:01Z · dana/pi · task_released ·
   {"state":"review","note":null,"handoff_id":null,"forced_over":null}`.
   Why it fails: P3 — the data column is the machine's audit payload; the
   reader wants "released to review". The
   server already humanizes handoff events on `/activity` (title + left to
   do). The fix: one shared event-summary function (kind + the one or two
   payload fields that matter per kind), raw JSON in a `<details>` or title
   (redesign §3 rule L6, §4.5).
3. **The Usage section spends two tables and a 70-word note on what is
   usually one number.** Rendered: a Rounds/Accepted table, a 7-column
   per-kind table where most cells are `0`, then "Turns / model calls: an
   attempt's or review's agent turns; for a lead window ... (70 words)". Why
   it fails: P1; on a task with one attempt the entire section says "$4.50".
   The fix: one line — `2 rounds · $4.50 (1/2 records costed)` — with the
   tables and note inside `<details>` (redesign §4.5).
4. **The metadata block is a two-column table pretending to be rows.**
   Rendered: a table of Created by / Updated / Workstream / Assignee /
   Lease. Why it fails (mildly): five short facts consume five rows of
   vertical space before the body; the same facts fit one definition line.
   The fix: a single meta line under the title (redesign §4.5).

## `/activity` — events feed

The page's question: **"What just happened across the fleet?"**

1. **The Detail column is raw JSON for every kind but handoffs.** Rendered:
   `task_claimed · {"lease_minutes":120,"from_state":"ready","agent":null}`;
   `lead_claimed · {"scope":null,"session":"lead-session-02","client":
   "mac-studio-1","reserved":false,"expires_at":"2026-12-29T09:56:01Z"}`.
   Why it fails: P3; the feed is unreadable as a narrative, which is the
   only reason to open it. Handoffs prove the pattern (title + Left to do).
   The fix: per-kind one-line summaries ("claimed for 120 min, from ready";
   "lead claimed by mac-studio-1, expires in 30 min"), JSON behind
   `<details>`/title (redesign §4.6).
2. **When is a machine timestamp; Who repeats the same actor forty times.**
   Rendered: `2026-12-29T09:26:01Z · dana/pi · ...` on every row. Why it
   fails: P3, plus repeated-value noise in a column meant for scanning. The
   fix: relative ages with title; group consecutive rows under day
   subheadings so the timestamp column can be short (redesign §4.6).
3. **Window controls are described, not offered.** Rendered: "The last 24
   hours, newest first. Change the window with `?hours=N` (at most 720)."
   Why it fails: an instruction to hand-edit the URL is the textbook missing
   affordance. The fix: offered window links (6 h · 24 h · 3 d · 7 d) in the
   pattern the overview's period links already use, and a project filter
   (`?project=` exists on `/p/{key}` events but not here) (redesign §4.6).
4. **The paired create+claim rows double the feed.** Rendered: every
   dispatched task contributes `task_created` and `task_claimed` seconds
   apart. Why it fails: volume; the feed's unit is "something happened to a
   task", not "a row per SQL insert". The fix (cheap version): collapse
   same-task adjacent events into one row with two verbs. The redesign
   leaves this unspecified until the summaries of finding 1 land (§4.6).

## `/usage` — spend

The page's question: **"What did the fleet cost, where?"** This page is
genuinely analytic, so tables and charts are right; the failures are P1 and
ordering.

1. **It opens with 83 words of accounting method.** Rendered: `COST_NOTE`
   then `NOT_COVERED` (`src/web/usage.rs`) before any number. Why it fails:
   P1 — the first screen of the money page is caveats. The fix: numbers
   first; one `<details> How these numbers are counted` holding both notes
   and the per-table footnotes (redesign §4.7).
2. **Legend syntax `153.70 (47/84)` is unexplained at the point of use**
   (also finding 6 on `/`). The fix: a column header note or title
   attribute; coverage matters once, not on every cell (redesign §4.7).
3. **The scorecard's method paragraph is the longest text on the page**
   ("How these figures are counted ... "). It is already below the fold and
   reads as documentation. The fix: the same `<details>` treatment; the
   scorecard is also where kind labels (design/experiment/feature/bug/docs)
   are explained — link the labels instead (redesign §4.7).

## `/p/{key}/about`, `/d/{project}/{path}` — markdown pages

The question: "read this document." They are small and already right: a
title, a meta line, rendered markdown. Two nits, not ranked: the doc page's
meta line shows `version 1 · dana, 2026-12-28T22:24:01Z` (P3 — relative
age); and `/p/{key}/about`'s back-link "back to NOVA" duplicates the nav
and the H1 link (drop it; redesign §4.8).

## `/inbox/token` — answer token

Right-sized for its job. It has the inbox's three modes (`/inbox` finding
2): signed in, it says so with a Sign out button and a 22-word paragraph
saying no token is needed; signed out, "Not signed in." and a Sign in
link; in token mode, a form with its instruction. One finding, in token
mode: the instruction paragraph (50 words) frontloads `autobahn-admin
token-create <you> --answer` — the only part the person at the browser
cannot do. Split it: the state line and form first; "How to issue a
token" as the collapsed detail; the signed-in paragraph shrinks to one
line (redesign §4.3 item 6).

## `/research*` — research portal pages

Audited from source (`Research.svelte`, `ResearchPapers.svelte`,
`ResearchDigest.svelte`, `ResearchFeedback.svelte`, `ResearchDay.svelte`);
they need a live researcher. These are the newest pages and already use the
patterns this audit asks for elsewhere: visible filter forms submitting as
GET, sortable column headers, pagination with "Page N of M", badges with
visible text, `<details>` for abstracts. Two findings:

1. **The flags match-line packs state into one sentence** ("N flags match;
   rows X to Y" / "page N is past the last page"). Minor P1; keep, but the
   past-the-last-page case should link back to page 1.
2. **Run URLs render as full `<code>` strings** in the Recent runs table,
   the widest cell of the table for a value nobody reads. Truncate with
   title (redesign §4.9).

## Error pages

`error.html` renders the title and message plainly ("Not Found / not found:
project \"NOVA.JSON\""). Adequate; no findings worth a task.

## Cross-page summary

| Pattern | Pages hit | Redesign rule |
| --- | --- | --- |
| P1 method prose inline | /, /inbox, /p/{key}, /t/{ref}, /usage, /inbox/token | L3 |
| P2 dead counts / hover-only reasons | /, /p/{key} board | L4 |
| P3 machine timestamps | /inbox, /t/{ref}, /activity, /d, /p/{key} events | L5 |
| P3 raw JSON payloads | /activity, /p/{key} events, /t/{ref} history | L6 |
| Unlike content on one page | /inbox (leads), /p/{key} (usage, events) | IA §2 |
| Filters described, not offered | /activity, /p/{key} board | L7 |
