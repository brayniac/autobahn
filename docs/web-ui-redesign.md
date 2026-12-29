# Web UI redesign: one question per page, one layout language

Proposal for AB-3999, 2026-12-29. Status: proposed; the owner questions in
§6 are open. The audit that motivates every change is
`docs/web-ui-audit.md`; the journal entry is
`docs/journal/2026-12-29-web-ui-redesign.md`.

Scope: presentation and interaction only. The server-rendered,
embedded-data approach stays (Svelte shells with a JSON data block, askama
for the task page, no client router, CSP unchanged — see
`docs/journal/2026-12-10-web-ui-svelte.md`). Nothing here changes a tool,
a state machine, or a write path; the UI stays read-only except question
answering, which already exists.

Alignment: AB-3996 (`docs/pipeline.md`, in review) makes the pipeline view
the project page's reading and adds a fleet `/pipeline` page. This document
is the layout language that view should land into; §4.2 defers the project
page's main body to it and changes only what surrounds it. AB-3986 (in
flight) removes the inbox's "Unstructured" section in favour of owner
to-dos; §4.3 assumes it and does not restyle that section.

## 1. The principle

Every page answers one question, stated in §2. Content that answers a
different question gets one line and a link, not a section. Fixed prose
that explains method gets a `<details>`, not a paragraph. Everything else
is rows: scannable, first-fact-first, with the action attached to the row.

## 2. Information architecture

| Page | The question it answers | Change |
| --- | --- | --- |
| `/` | Is anything waiting on me; is the fleet moving? | Slim to the table; link counts; badge reason inline (§4.1) |
| `/pipeline` (AB-3996) | Where does every project's work stand? | Built by AB-3996; adopts rules §3 |
| `/p/{key}` | Where does this project's work stand? | Pipeline view per AB-3996; surrounding sections compress (§4.2) |
| `/t/{ref}` | What is this task; what happened on it? | Relative ages, humanized history, usage one-liner (§4.5) |
| `/inbox` | What must I decide or unblock right now? | Owner actions only; instructions out; leads out (§4.3) |
| `/leads` (new) | Are the leads healthy; who holds what? | New page: today's inbox Leads + Clients tables (§4.4) |
| `/activity` | What just happened? | Humanized events, window links, project filter (§4.6) |
| `/usage` | What did it cost, where? | Numbers first, method behind `<details>`, heatmaps live here (§4.7) |
| `/p/{key}/about`, `/d/...` | Read this document | Meta-line age only (§4.8) |
| `/inbox/token` | Set up answering | Reorder: state, form, then how-to (§4.3) |
| `/research*` | What did the researcher find? | Already the house pattern; two nits (§4.9) |

The nav gains `Leads`; everything else keeps its tab. The default landing
page (today `/`; possibly `/pipeline` once it exists) is owner taste →
question Q2 in §6.

## 3. The layout language

Rules, numbered so tasks and reviews can cite them. L1-L2 are the frame,
L3-L8 fix the audit's three failure patterns.

- **L1 — one question per page.** A section that answers a different
  question renders as one summary line linking to the page that owns it.
  A page's first screen must answer its question with no scrolling.
- **L2 — rows, not paragraphs.** Repeating data renders as a table or a
  one-line-per-item list. The row's first element is the fact the page's
  question needs (the state, the age, the count), then the identifier,
  then detail. Prose paragraphs are only for genuinely narrative content:
  markdown bodies, handoffs, question text.
- **L3 — no inline method prose.** A fixed explanation (what a heatmap
  square is, how costs are counted, how rows are ordered) lives in one
  `<details class="method">How these numbers are counted</details>` per
  page, closed by default. Instructions for an action appear only at the
  point of the action, only when it is possible, and in one line. Ordering
  is shown by grouping and headings, never described in a sentence.
- **L4 — a count is a link.** Any rendered count of listable things links
  to the list, filtered to exactly those things (`?state=`,
  `?proposed=true`, `?stage=` once AB-3996 lands). A status badge carries
  its reason as visible text, not only `title`.
- **L5 — ages, not timestamps.** A time renders as `rel_age` ("9 min
  ago", "3 d ago") with the RFC 3339 instant in `title`. Columns of
  machine timestamps are a defect. Durations render humanized ("32 min",
  not "1920s"). One shared helper serves every page (`rel_age` exists;
  its doc comment already names this rule).
- **L6 — payloads are summarized, JSON is secondary.** An event renders
  as a one-line human summary derived per kind ("claimed for 120 min,
  from ready"; "released to review"; "lead claimed by mac-studio-1").
  The raw JSON stays reachable (`<details>` or `title`), never as the
  primary cell. One summary function in the server feeds `/activity`,
  `/p/{key}` events and `/t/{ref}` history, so they cannot drift.
- **L7 — filters are forms.** When a page supports query filtering, it
  shows the research pages' pattern: a `.filters` form of selects/inputs
  submitting as a plain GET (CSP-safe, no JS state), plus a `Clear` link.
  An active filter renders as `label ✕` where ✕ is the clear link. URL
  parameters remain the API; the form is their affordance.
- **L8 — empty states are one small line.** An empty section renders
  `<p class="muted">None.</p>` (or disappears when it is conditional, as
  Failed notifications already does). No heading + explanation for
  absence; no advice inside empty states except the single action that
  fills it ("No proposed tasks." needs nothing; "No answer token — set
  one" earns its link).
- **L9 — consistent interaction look.** Links are for navigation, buttons
  for actions (QuestionCard already does this); anything clickable gets
  underline-on-hover and the focus ring from theme.css; nothing
  non-interactive imitates a tag or button. Hover-only information is
  allowed only as the secondary copy of something already visible (L4,
  L5).

These rules are what the AB-3996 pipeline view should be built in: its
task rows (ref, title, `stage_detail`) are L2 rows; its stage counts are
L4 links; its ages come from L5; its "+N more" caps follow the board's.

## 4. Per page

### 4.1 `/` projects overview

Audit findings 1-6. Target rendering, top to bottom:

1. H1 `Projects`.
2. The projects table, reordered to the page's question:
   `Project · Status (badge + inline reason, linked) · Needs you (count,
   links to /inbox filtered or the project) · In progress · Review ·
   Open (backlog+ready+blocked total) · Proposed · Flags · Last activity
   · Spend {period}`.
   Every count cell links per L4: `?state=in_progress`, `?state=review`,
   `?proposed=true`; Open links to the project page. Spend cell shows
   `$153.70`, coverage in `title`.
3. The period links line (unchanged pattern), ending with the Usage link.
4. Nothing else. The three heatmaps move to `/usage` (which already owns
   spend analysis); "Recent memory activations" moves to `/activity` as
   rows (they are events); the method paragraphs go with the heatmaps
   into the `/usage` `<details>`; the "Data as JSON" line becomes a small
   `JSON` link beside the H1 (every page gets the same, replacing per-page
   footer sentences).

Interim step prototyped in this change (small, no layout rework): count
cells and the proposed/flags columns became links, and the heatmap
explainer collapsed into a `<details>` (see `web/src/pages/Overview.svelte`
diff). The column reorder and the heatmap move are task W2.

When AB-3996's `/pipeline` lands, Q2 (§6) decides whether `/` redirects to
it or keeps this table; the two must not both try to be the fleet answer.

### 4.2 `/p/{key}` project page

Audit findings 1-6. The main body is AB-3996's pipeline view (strip order,
Waiting band, `?stage=`, `?view=board`); this proposal does not respecify
it. Around it:

1. Header: `NOVA · Checkout service` with `About` link (unchanged), the
   muted meta line (customer · status · repo) stays.
2. **Lead**: one line per L1 — the lead-state phrase ("Lead held by
   mac-studio-1, expires in 20 min — 12 reviews, 4 answered questions
   queued"), linking to `/leads`. The settings sentence ("Automatic lead
   on · requires no tags · unattended merge allowed") compresses to
   title-text on the line. The Clients table moves to `/leads` (§4.4);
   if no capable client is alive while the project needs a lead, the line
   turns into the alert row (same red treatment as the inbox alert).
3. **Board/pipeline** (AB-3996). Board keeps per-column caps; adds the L7
   filter row (workstream select, state select, proposed toggle); the
   Inbox column renders proposals as one-line rows without priority tags
   and without per-card "held created by X" when every card shares the
   creator (say it once in the column subtitle).
4. **Workstreams**: the current table is already L2; keep, with Open/Done
   counts linked per L4 (`?ws=slug`, `?ws=slug&state=done`).
5. **Usage**: one line — `Spend 30 d: $153.70 · 41 attempts · 3 reviews ·
   6 lead windows` — linking to `/usage?project=KEY` (task W5 adds that
   filter). Everything else (chart, three tables, heatmaps, notes) leaves
   the page; it is all on `/usage`.
6. **Recent activity**: the last 5 events as L6 one-liners, then a link
   to `/activity?project=KEY` (task W6 adds that filter). No raw JSON.
7. **Docs**: keep the table (it is small and right); `Updated by` gains
   the L5 age.

### 4.3 `/inbox`

Audit findings 1-4 (finding 5 moves with the Leads section). After this
and AB-3986 the inbox is exactly the owner's queue:

1. **Questions** — QuestionCards as today, minus the intro paragraph.
   Token affordance per L3/L8: when `localStorage` has no token, one line
   above the first card — `Answering is off: no answer token. Set one.` —
   and the fieldsets disabled; with a token, nothing. The card keeps its
   present form (it is the one good action affordance in the UI).
2. **Owner to-dos** (AB-3986's replacement for Unstructured) — that
   change owns the rendering; this document only reserves the slot after
   Questions.
3. **Problems** — Alerts and Failed notifications merge into one
   conditional section ("Problems"), absent when empty (L8). Alert rows
   keep their text (it is already actionable); the notifications table
   drops `About`/`Kind` into the row title and keeps Project · Task ·
   Failed (age) · Error.
4. **Proposed tasks** — the table becomes: Task · Title · Project · By ·
   Age (L5) · one `view` link. The excerpt column goes to the row's
   `title` attribute. The intro paragraph is deleted; the only
   instruction, because the UI cannot accept/decline, is one muted line
   under the heading: `Accept or decline with accept_task / update_task.`
   (10 words, the minimum until a write affordance is decided — Q3 in
   §6.)
5. **Research flags** — the per-project count table stays (3 columns,
   already L2/L4: count links to `?proposed=true`); intro deleted.

`/inbox/token`: reorder to state line → form → `<details>`How to issue a
token`</details>` containing the `autobahn-admin token-create` line.

### 4.4 `/leads` (new page)

Today's inbox Leads section plus the project pages' Clients tables, on the
page whose question is "are the leads healthy?". Rendering:

1. **Leads table**, one row per project in the inbox's current order
   (needed → held → expired → off → quiet), which the grouping makes
   visible per L3: Project · State (badge: Needs a lead / Held / Expired
   / Off / Quiet) · Holder (client, session in `title`) · Expires (L5
   age) · Demand (the `demand_text` counts, each count linking per L4
   once `?stage=` exists) · Oldest (L5).
2. **Clients table**, one row per registered client: Client · Leads
   (projects) · Tags · Seen (L5) · State (alive/stale; "missing: X" only
   when not capable). Facts in `title`.
3. No intro prose; the ordering sentence and the alert how-to die with
   the move (their content is the grouping and the alert row).

`/inbox.json` keeps `leads` for compatibility until the clients that read
it move (check: autobahn-client does not read it; only tests pin it).

### 4.5 `/t/{ref}` task page

Audit findings 1-4. Keep the section order (header, body, acceptance,
questions, group, handoffs, attempts, usage, history). Changes:

1. All dates/durations per L5. Prototyped in this change
   (`templates/web/task.html` + `src/web/mod.rs`): created/updated,
   lease expiry, question asked/answered/applied/withdrawn stamps,
   handoff headings, attempt Recorded column and review stamps now render
   as ages with the instant in `title`; attempt duration renders as
   minutes.
2. The metadata table becomes one meta line: `created by dana 3 d ago ·
   updated 26 h ago · ws obs · assignee dana/pi · lease dana/pi, expires
   in 20 min`.
3. Usage per L1: `2 rounds · $4.50 (1 of 2 records costed)` as the
   visible line; both tables and the 70-word note inside `<details>`.
4. History rows per L6 (shared summary function, task W4): `released to
   review`, `claimed for 120 min, from ready`, `question #q1 asked
   (2 options, recommends keep)`; JSON in `<details>`.

### 4.6 `/activity`

Audit findings 1-4:

1. Detail column per L6 (same shared function as the task page).
2. When per L5, with day-group subheadings; Who stays (it differs across
   the fleet).
3. The `?hours=` sentence becomes offered links: `6 h · 24 h · 3 d ·
   7 d · 30 d`, current bold, in the period-links pattern; the overflow
   notes stay (they are real state, not method).
4. A project select per L7 (`?project=KEY`, server-side filter, task
   W6) — today project filtering requires visiting each project page.
5. Optional, after the above: collapse same-task adjacent created+claimed
   pairs into one row ("created and claimed by dispatch").

### 4.7 `/usage`

Audit findings 1-3:

1. Order: By-project table → per-day chart → heatmaps (arriving from `/`)
   → breakdown tables → scorecard.
2. One `<details>`How these numbers are counted`</details>` directly
   under the H1 holding COST_NOTE, NOT_COVERED, the unattributed-lead
   footnote, the task-spend footnote and the heatmap legend. Nothing else
   on the page explains method.
3. `(47/84)` coverage: the By-project and Top-tasks cells show the dollar
   value; coverage goes to `title` and one column-header footnote `*
   records with a recorded cost / all records`, stated once.
4. Gains `?project=KEY` (task W5) so the project page's one-line summary
   has somewhere to link; with the filter set, the By-project table
   becomes the per-day + breakdown of that project (what `/p/{key}`'s
   usage section is today).

### 4.8 `/p/{key}/about`, `/d/{project}/{path}`

Meta lines per L5 (`version 1 · dana, 13 h ago`); drop the about page's
"back to KEY" line (the H1 already links the project). Nothing else; these
pages are right.

### 4.9 `/research*`

Already the house pattern (L2/L4/L7 throughout). Two nits when next
touched: truncate run URLs with `title`; the "page N is past the last
page" notice links to page 1. Not worth their own task.

## 5. Ruled out

- **A client-side framework migration / client router.** The complaint is
  presentation, not architecture; the embedded-data Svelte shells render
  fine and keep CSP strict (no `connect-src` widening beyond the
  overview's poll). Reopen only if a page needs interaction that
  server-round-trip GET forms cannot express (none in §4 does).
- **Write actions in the UI beyond answering** (accept/decline proposed
  tasks, filter-free task edits). The UI is deliberately read-only with
  one authenticated exception (the answer token, AB-2543 design); adding
  writes means auth, CSRF and audit decisions out of scope for a
  presentation redesign. Q3 asks the owner whether accept/decline is
  wanted; until then the affordance is the one-line instruction (§4.3).
- **Client-side tables (sort/filter in JS).** Sorting/filtering stays in
  the URL (L7) so views are shareable and the server stays the one source
  of ordering. Reopen for a table that demonstrably needs re-sorting
  in-page (none found).
- **Removing the board in favour of the pipeline view.** AB-3996 §7
  explicitly keeps the board for operators; this proposal styles it, not
  replaces it.
- **Per-page custom CSS beyond theme.css.** The theme's tokens cover
  everything in §4; new classes (`.method`, `.meta`) are shared rules in
  theme.css, keeping the no-hex-outside-theme test meaningful.

## 6. Owner questions (to file as ask_owner on AB-3999)

**Q1 — inbox scope.** "The redesign moves the Leads section (and the
project pages' Clients tables) to a new `/leads` page, leaving the inbox
to questions, to-dos, intake and problems (docs/web-ui-redesign.md §4.3,
§4.4). OK?" Options: (a) yes, move it; (b) keep leads on the inbox,
compressed to the state badges only; (c) other. Recommendation: (a) — the
inbox is the page the owner polls, and lead operations is a different
mode of reading it.

**Q2 — the landing page.** "When AB-3996's fleet `/pipeline` page exists,
what is `/`?" Options: (a) `/` becomes the pipeline page, the projects
table moves to `/projects`; (b) `/` keeps the (slimmed) projects table,
pipeline stays at `/pipeline`; (c) decide after using both for a week.
Recommendation: (c) — same shape as pipeline.md Q2, and the two answers
should be made together.

**Q3 — accept/decline affordance.** "Proposed tasks can only be accepted
from an MCP client today; the inbox names the tools in one line. Should
the inbox get real accept/decline buttons behind the existing answer-token
auth (a new write endpoint, same token model as answering)?" Options: (a)
yes, with the answer token; (b) no, the one-line instruction is enough;
(c) later. Recommendation: (c) — do the presentation redesign first; the
token model extension is its own small design.

**Q4 — visual direction.** "The redesign keeps the current theme (type
scale, colours, spacing) and spends its budget on density/affordances.
Any visual-direction change wanted on top (e.g. denser type, lighter
chrome, different header)?" Options: (a) keep the theme as is; (b) also
tighten the type scale one step (13px base) for density; (c) other (say
what). Recommendation: (a) — the theme is not what the complaint names.

## 7. Implementation tasks

Filed on the AB backlog (or drafted in the dispatch handoff if filing is
unavailable), each self-contained; order within phases is the suggested
order. W1 ships with this proposal.

- **W1 (this change): seed fixture + overview links + task-page ages.**
  `examples/seed_ui_fixture.rs`; Overview count-link + `<details>`
  prototype; task.html L5 ages. Acceptance: audit §Method reproducible;
  router/vitest tests updated; web-dist rebuilt.
- **W2: overview slimmed to its table.** §4.1 items 2-4: column reorder,
  badge reason inline, heatmaps+activations+method prose off the page
  (heatmaps and notes to `/usage`, activations to `/activity`); JSON link
  beside H1. Acceptance: `/` first screen is the table alone at 1400px
  with 3 projects; every count cell links to the filtered view it counts
  (L4); no `<p class="muted">` of method text remains on `/`; overview
  vitest + router tests pin the links; web-dist rebuilt.
- **W3: inbox = owner queue; `/leads` page.** §4.3 items 1, 3-5 and §4.4:
  intros deleted, token state line, Problems merge, proposed table (L5
  age, title-excerpt, view link), `/leads` with leads + clients tables,
  nav gains Leads, `/leads.json`. Does not touch the Unstructured/to-dos
  slot (AB-3986). Acceptance: inbox shows no fixed prose except the one
  accept/decline line; no-token state shows the disabled forms + line;
  `/leads` groups by state with L5 ages; router tests for `/leads`,
  `/leads.json`; `inbox.json` `leads` field unchanged; web-dist rebuilt.
- **W4: one event-summary function; humanized history and activity.**
  §4.5 item 4, §4.6 items 1-2: a server-side `fn event_summary(kind,
  &data) -> String` covering every kind the feeds show (claim, release,
  complete, create, update, handoff [keeps the title + left-to-do
  rendering], review, question asked/answered/applied, lead claim/release
  /expired/forced, alert raised/cleared, group events; unknown kinds fall
  back to the JSON excerpt); `/activity`, `/p/{key}` events and
  `/t/{ref}` history render it with JSON in `<details>`; L5 ages on all
  three. Acceptance: no raw-JSON primary cell on the three pages; a
  table-driven test pins one summary per kind; unknown kind falls back;
  web-dist rebuilt.
- **W5: `/usage?project=KEY`; project page usage becomes one line.** §4.7
  items 1-4, §4.2 item 5: the filter param (validated like `?state=`),
  heatmaps + method `<details>` on `/usage`, the project page's Usage
  section reduced to the one-line summary + link. Acceptance: `/usage?
  project=NOVA` shows only NOVA and names the filter with a clear link
  (L7); `/p/NOVA` usage section is one line + link; method text appears
  exactly once, inside `<details>`; router tests pin the param and an
  unknown key; web-dist rebuilt.
- **W6: `/activity` window links + `?project=` + day grouping.** §4.6
  items 2-4. Acceptance: window links offered (6 h-30 d, current bold);
  `?project=` filters server-side and renders as an L7 form; events group
  under day headings; router tests pin both params; web-dist rebuilt.
- **W7: project page lead line + board filter row + inbox column rows.**
  §4.2 items 2-3 (the parts AB-3996's tasks do not already cover: the
  one-line Lead section linking `/leads`, the L7 filter form over the
  board, proposal rows without priority/creator repetition). Blocked on
  W3 (`/leads` must exist to link). Acceptance: Lead section is one line
  (alert-styled when a needed lead has no capable client); filter form
  round-trips `?ws=`+`?state=`+`?proposed=`; Clients table gone from the
  page; router tests updated; web-dist rebuilt.
- **W8: task page meta line + usage one-liner.** §4.5 items 2-3.
  Acceptance: the metadata table is a single meta line; Usage renders the
  one-line summary with tables + note in `<details>`; web.rs tests
  updated.

Dependencies: W4 before or with W6 (shared function); W3 before W7; the
rest are independent. AB-3996's tasks 3-4 (pipeline views) build in this
language (L2/L4/L5 rows, `stage_detail` as the row's detail).
