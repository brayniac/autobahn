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

## Alignment

**AB-3996 (`docs/pipeline.md`, merged in #310).** The owner answered its
questions on 2026-12-29 (AB-4044 folds the answers into `docs/pipeline.md`
section 10): the stage view is the default
project page, the board stays one click away under `?view=board`, and the
stage names are the state names (inbox, backlog, research, ready,
development, measuring, review, merge, needs-you, blocked, done,
canceled). The project stage view is AB-4045 (pipeline.md task 3); the
fleet `/pipeline` page is pipeline.md task 4. This document is the layout
language those views land into; §4.2 defers the project page's main body
to them and changes only what surrounds it.

One rule this document needs from AB-4045, because every count link here
targets the board: **a `/p/{key}` URL with `?state=` or `?proposed=` and no
`?view=` renders the board**, as `?view=board` would. The stage view is the
default only for a URL with neither. So `/p/NOVA?state=review` keeps
listing the review tasks after the stage view becomes the default, and an
explicit `?view=pipeline` with `?state=` is the board's unknown-filter case
(an empty view with a note). AB-4045's router tests should pin both. `?ws=`
alone does not select the board, so a link or form that filters the board by
workstream carries `view=board` itself (§4.2 items 2 and 5).

**AB-3986 (owner to-dos vs questions; in flight on `task/ab-3986`).** It
replaces the inbox's "Unstructured" section with "Waiting on you" (one
`ActionRow` per owner action, with Done and decline) and adds a muted
"needs-conversion" line counting needs-owner tasks with no open question.
§4.3 reserves that slot and W3 leaves both renderings alone: they are
AB-3986's to style (the intro under "Waiting on you" is fixed prose and
should follow L3 there).

## 1. The principle

Every page answers one question, stated in §2. Content that answers a
different question gets one line and a link, not a section. Fixed prose
that explains method gets a `<details>`, not a paragraph. Everything else
is rows: scannable, first-fact-first, with the action attached to the row.

## 2. Information architecture

| Page | The question it answers | Change |
| --- | --- | --- |
| `/` | Is anything waiting on me; is the fleet moving? | Slim to the table; link counts; badge reason inline (§4.1) |
| `/pipeline` (pipeline.md task 4) | Where does every project's work stand? | Built by that task; adopts rules §3 |
| `/p/{key}` | Where does this project's work stand? | Stage view per AB-4045; surrounding sections compress (§4.2) |
| `/t/{ref}` | What is this task; what happened on it? | Relative ages, humanized history, usage one-liner (§4.5) |
| `/inbox` | What must I decide or unblock right now? | Owner actions only; instructions out; leads out (§4.3) |
| `/leads` (new) | Are the leads healthy; who holds what? | New page: today's inbox Leads + Clients tables (§4.4) |
| `/activity` | What just happened? | Humanized events, window links, project filter (§4.6) |
| `/usage` | What did it cost, where? | Numbers first, method behind `<details>`, heatmaps live here (§4.7) |
| `/p/{key}/about`, `/d/...` | Read this document | Meta-line age only (§4.8) |
| `/inbox/token` | How does this browser answer? | Per sign-in mode: state, then the form, then how-to (§4.3) |
| `/research*` | What did the researcher find? | Already the house pattern; two nits, not filed (§4.9) |
| `/api/oidc/login`, `/api/oidc/callback`, `/api/logout` | (sign-in steps) | Sign-in, its result page and logout (AB-3948, #316), routed only with `serve --config`; unchanged |

The JSON twins (`/overview.json`, `/inbox.json`, `/activity.json`,
`/usage.json`, `/heatmaps.json`, `/p/{key}/usage.json`,
`/p/{key}/about.json`, `/d.json/...`, `/research*.json`) are the pages'
data and change only where a task below says so.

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
- **L4 — a count links to exactly what it counts, or stays text.** A
  rendered count of listable things links to a list that shows those
  things and nothing else: `?state=X` for a per-state count, `?ws=slug`
  for a workstream's open count, `?stage=` once AB-4045 lands. The board's
  `?proposed=true` lists open proposed tasks and research flags together
  (its Inbox column), so it is the target of a count of both — the
  project brief's `inbox.tasks` — and of neither count alone. A count with
  no list that matches it exactly (a done count: the board has no Done
  column; an attention total) stays plain text. A status badge carries its
  reason as visible text, not only `title`.
- **L5 — ages, not timestamps.** A time renders as `rel_age` ("9 min
  ago", "3 d ago") inside `<time datetime="RFC 3339">`, with the instant
  also as the element's `title` for hover. A future time reads "in 20
  min"; a deadline that has passed says so in words ("expired 3 h ago",
  not "expires 3 h ago"). Columns of machine timestamps are a defect.
  Durations render humanized ("32 min", not "1920s"). One shared helper
  serves every page (`rel_age` and the `stamp` helpers in
  `src/web/mod.rs`).
- **L6 — payloads are summarized, JSON is secondary.** An event renders
  as a one-line human summary derived per kind ("claimed for 120 min,
  from ready"; "released to review"; "lead claimed by mac-studio-1").
  A kind with no summary of its own reads as its name in words
  ("model changed"), never as its JSON. The raw JSON stays reachable in a
  `<details>` on the row, never as the primary cell. One summary function
  in the server feeds `/activity`, `/p/{key}` events and `/t/{ref}`
  history, so they cannot drift.
- **L7 — filters are forms.** When a page supports query filtering, it
  shows the research pages' pattern: a `.filters` form of selects/inputs,
  plus a `Clear` link. The CSP's `form-action 'none'` blocks a plain GET
  submit, so the form's `onsubmit` calls `preventDefault()` and navigates
  with `window.location.assign` to the URL the form names, keeping no JS
  state (`web/src/pages/ResearchPapers.svelte`, `web/src/pages/Usage.svelte`;
  corrected in AB-4426).
  An active filter renders as `label ✕` where ✕ is the clear link. URL
  parameters remain the API; the form is their affordance. A form offers
  only combinations the page can show; one it cannot show gets a note
  naming what was asked, never an empty page with no explanation.
- **L8 — empty states are one small line.** An empty section renders
  `<p class="muted">None.</p>` (or disappears when it is conditional, as
  Failed notifications already does). No heading + explanation for
  absence; no advice inside empty states except the single action that
  fills it ("No proposed tasks." needs nothing; "Answering is off: not
  signed in. Sign in." earns its link).
- **L9 — consistent interaction look.** Links are for navigation, buttons
  for actions (QuestionCard already does this); anything clickable gets
  underline-on-hover and the focus ring from theme.css; nothing
  non-interactive imitates a tag or button. Hover-only information is
  allowed only as the secondary copy of something already visible (L4,
  L5).

These rules are what the AB-4045 stage view and the `/pipeline` page
should be built in: their task rows (ref, title, `stage_detail`) are L2
rows; their stage counts are L4 links; their ages come from L5; their
"+N more" caps follow the board's.

## 4. Per page

Each numbered item below is assigned to exactly one task in §7; the table
at the end of §7 maps them.

### 4.1 `/` projects overview

Audit findings 1-6. Target rendering, top to bottom:

1. H1 `Projects`, with a small `JSON` link beside it (replacing the "Data
   as JSON" footer sentence).
2. The projects table, reordered to the page's question:
   `Project · Status · In progress · Review · Blocked · Ready · Backlog ·
   Inbox · Last activity · Spend {period}`.
   - **Status** is the badge followed by its reason as visible text
     (`Needs you — 4 owner decisions, 18 proposed`). For a "Needs you"
     badge the reason links to `/inbox` (the inbox lists every project's
     items; it has no project filter, and none is added here); for every
     other badge it is text.
   - **In progress · Review · Blocked · Ready · Backlog** link to
     `/p/{key}?state=in_progress` and so on (L4); a zero stays text.
   - **Inbox** replaces the Proposed and Research flags columns: one count,
     the brief's `inbox.tasks` (open proposed tasks, research flags
     included), linking to `/p/{key}?proposed=true`, which lists exactly
     those (up to its cap of 500, with its own note past it). The split
     goes in the cell's `title` ("18 proposed, 7 research flags"). The
     overview row gains an `inbox` field for it.
   - **Attention** is dropped as a column: what it counts is in the
     Status reason, and it has no list to link to.
   - **Spend** shows `$153.70`; record coverage `(47/84)` moves to the
     cell's `title`.
3. The period links line (unchanged pattern), ending with the Usage link.
4. Nothing else. The three heatmaps and their method notes leave `/` for
   `/usage` (which W5 makes their home); "Recent memory activations"
   leaves for `/activity`, where W6 lists them as rows (they are events).

Interim step prototyped in this change (W1): the per-state counts
(Backlog, Ready, In progress, Review, Blocked) link to `?state=`; Proposed
and Research flags stay text, because `?proposed=true` shows both kinds and
neither count alone is what it lists (on the fixture 18 and 7 against a
list of 25); the heatmap explainer collapsed into a `<details>`
(`web/src/pages/Overview.svelte`). The rest is task W2.

When `/pipeline` lands, Q2 (§6) decides whether `/` redirects to it or
keeps this table; the two must not both try to be the fleet answer.

### 4.2 `/p/{key}` project page

Audit findings 1-6. The main body is AB-4045's stage view (strip order,
Waiting band, `?stage=`, `?view=board`); this proposal does not respecify
it. Around it (the header — `NOVA · Checkout service`, `About` link, the
muted customer · status · repo line — stays as it is):

1. **Lead**: one line per L1 — the lead-state phrase ("Lead held by
   mac-studio-1, expires in 20 min — 12 reviews, 4 answered questions
   queued"), linking to `/leads`. The settings sentence ("Automatic lead
   on · requires no tags · unattended merge allowed") moves to the line's
   `title`. The Clients table moves to `/leads` (§4.4). When the project
   needs a lead and no capable client is alive, the line is the alert row
   (the inbox alert's red treatment).
2. **Board filter row** over the board (shown under `?view=board`, and on
   the board URLs of the Alignment rule): an L7 form with a workstream
   select (`ws`) and a state select (`state`: the five board columns),
   submitting as GET with a hidden `view=board`, so that a workstream alone
   stays on the board, and a `Clear` link to `?view=board`. Proposals are
   not a form field: an `Inbox only` link beside the form goes to
   `?proposed=true` alone, so the form cannot submit `?proposed=true` with
   `ws` or `state`.
3. **Combinations the board cannot show** get a note, per L7. Today
   `?proposed=true` with `?ws=` or `?state=` renders no columns and no
   note (`src/web/mod.rs`, the `inbox_only` and `show_inbox` checks): the
   Inbox column is not shown under a filter and every state column is
   skipped. The board keeps that result and adds the note `proposed=true
   lists the Inbox column and does not combine with ws or state`, with
   links to `?proposed=true` and to the same URL without `proposed`.
   `?state=done` and `?state=canceled` already get the unknown-state note
   ("no board column for state …") and stay so.
4. **Inbox column rows**: proposals render as one-line rows (ref, title,
   L5 age) without the priority tag, and the per-card "held created by X"
   is said once in the column header ("proposed by dana/scout") when every
   card shares the creator.
5. **Workstreams**: the table stays (it is already L2). Its Open count
   links to `?view=board&ws=slug` (L4: the board under a workstream filter
   lists exactly its open tasks); its Done count stays text, because the
   board has no Done column and `?ws=slug&state=done` is the unknown-state
   note.
6. **Usage**: one line — `Spend 30 d: $153.70 · 41 attempts · 3 reviews ·
   6 lead windows` — linking to `/usage?project=KEY`. Everything else
   (chart, three tables, heatmaps, notes) leaves the page; it is all on
   `/usage` under that filter.
7. **Recent activity**: the last 5 events as L6 one-liners, then a link
   to `/activity?project=KEY`. No raw JSON in the primary cell.
8. **Docs**: the table stays (it is small and right); `Updated by` gains
   the L5 age.

### 4.3 `/inbox` and `/inbox/token`

Audit findings 1-4 (finding 5 moves with the Leads section). After this
and AB-3986 the inbox is exactly the owner's queue.

Answering has three modes since sign-in (AB-3948, #316). `data.auth` in
the page's data says which: `null` when `serve` runs without `--config`
(token mode); an object when sign-in is configured, whose `actor` is the
signed-in person or `null`. With sign-in configured, the page deletes any
stored answer token and answers with the session cookie, so a stored
token says nothing about whether answering works. Every rule below keys on
the mode first:

| Mode | Questions state line | Answer forms |
| --- | --- | --- |
| Signed in (`auth.actor` set) | `Signed in as dana · Sign out` (today's line, kept) | enabled |
| Sign-in configured, signed out (`auth.actor` null) | `Answering is off: not signed in. Sign in.` (links `/api/oidc/login`) | disabled |
| Token mode (`auth` null), token stored | none | enabled |
| Token mode, no token stored | `Answering is off: no answer token in this browser. Set one.` (links `/inbox/token`) | disabled |

A submit that the server refuses (401: the session expired or the token
was revoked) keeps QuestionCard's present error handling.

1. **Questions** — QuestionCards as today, minus the intro paragraph
   ("Owner questions from leads, newest first." and its token sentence),
   with the state line of the table above the first card. The card keeps
   its present form (it is the one good action affordance in the UI). With
   no question but an open action, the state line stands above "Waiting on
   you" instead.
2. **Waiting on you** (AB-3986's replacement for Unstructured) — that
   change owns the rendering, its intro and its needs-conversion line;
   this document reserves the slot after Questions. One thing is added to
   it: an action is answered through the same endpoint, so in the two
   modes where the table disables the answer forms, the row's buttons are
   disabled too (`ActionRow` takes a disabled flag).
3. **Problems** — Alerts and Failed notifications merge into one
   conditional section ("Problems"), absent when both are empty (L8).
   Alert rows keep their text (it is already actionable) and lose the
   34-word intro; the notifications table drops `About`/`Kind` into the
   row's `title` and keeps Project · Task · Failed (L5) · Error, without
   its intro.
4. **Proposed tasks** — the table becomes: Task · Title · Project · By ·
   Age (L5) · one `view` link. The excerpt column goes to the row's
   `title` attribute. The intro paragraph is deleted; the only
   instruction, because the UI cannot accept/decline, is one muted line
   under the heading: `Accept or decline with accept_task / update_task.`
   (the minimum until a write affordance is decided — Q3 in §6.)
5. **Research flags** — the per-project count table stays (3 columns,
   already L2/L4: the count links to `?proposed=true`, which lists the
   flags with the other proposed tasks, so the cell's `title` says "7 of
   the 25 listed there"); intro deleted.
6. **`/inbox/token`**, per mode:
   - Signed in: `Signed in as dana.` with `Sign out`, and one line `No
     answer token is needed.`; no form.
   - Sign-in configured, signed out: `Not signed in.` and a `Sign in`
     link; no form.
   - Token mode: the state line (`This browser has an answer token.` /
     `No answer token is set.`), then the form (Token, Check and save,
     Forget), then `<details><summary>How to issue a token</summary>`
     holding today's paragraph (the `autobahn-admin token-create <you>
     --answer` line and where the token is kept).
   - Every mode ends with `Back to the inbox`, as today.

### 4.4 `/leads` (new page)

Today's inbox Leads section plus the project pages' Clients tables, on the
page whose question is "are the leads healthy?". Rendering:

1. **Leads table**, one row per project in the inbox's current order
   (needed → held → expired → off → quiet), shown by grouping under those
   headings per L3: Project · State (badge: Needs a lead / Held / Expired
   / Off / Quiet) · Holder (client, session in `title`) · Expires (L5) ·
   Demand (the `demand_text` counts; each links per L4 once `?stage=`
   exists, text until then) · Oldest (L5).
2. **Clients table**, one row per registered client: Client · Leads
   (projects) · Tags · Seen (L5) · State (alive/stale; "missing: X" only
   when not capable). Facts in `title`. Check the "stale" reading against
   `sweep_stale_clients`' threshold (audit `/p/{key}` finding 4).
3. No intro prose; the ordering sentence and the alert how-to go with the
   move (their content is the grouping and the alert row).

`/inbox.json` keeps `leads` for compatibility until the clients that read
it move (autobahn-client does not read it; only tests pin it).

### 4.5 `/t/{ref}` task page

Audit findings 1-4. Keep the section order (header, body, acceptance,
questions, group, handoffs, attempts, usage, history). Changes:

1. All dates/durations per L5. Prototyped in this change (W1,
   `templates/web/task.html` + `src/web/mod.rs`): created/updated, lease
   expiry ("expires in 20 min", or "expired 3 h ago" between a lease's
   end and the sweep), question asked/answered/applied/withdrawn stamps,
   group selection, handoff headings, the attempts' Recorded column,
   review stamps and the History When column render as ages in
   `<time datetime>`; attempt duration renders humanized.
2. The metadata table becomes one meta line: `created by dana 3 d ago ·
   updated 26 h ago · ws obs · assignee dana/pi · lease dana/pi, expires
   in 20 min`.
3. Usage per L1: `2 rounds · $4.50 (1 of 2 records costed)` as the
   visible line; both tables and the 70-word note inside `<details>`.
4. History rows per L6 (the shared summary function): `released to
   review`, `claimed for 120 min, from ready`, `question #q1 asked
   (2 options, recommends keep)`; JSON in a `<details>` on the row.

### 4.6 `/activity`

Audit findings 1-4:

1. Detail column per L6 (the same shared function as the task page).
2. When per L5.
3. Day-group subheadings (`Today`, `Yesterday`, then the date); Who stays
   (it differs across the fleet).
4. The `?hours=` sentence becomes offered links: `6 h · 24 h · 3 d ·
   7 d · 30 d`, current bold, in the period-links pattern; the overflow
   notes stay (they are real state, not method).
5. A project select per L7 (`?project=KEY`, a server-side filter, an
   unknown key gets a note) — today project filtering requires visiting
   each project page.
6. Recent memory activations (moving from `/`) list as rows under their
   own heading, after the events, in the same L5/L2 form, with the same
   14-day window the overview uses today.

Not specified: collapsing a task's adjacent created+claimed rows into one.
Reopen if the feed still reads as too long after items 1-4.

### 4.7 `/usage`

Audit findings 1-3:

1. Order: By-project table → per-day chart → heatmaps (arriving from `/`)
   → breakdown tables → scorecard.
2. One `<details>`How these numbers are counted`</details>` directly
   under the H1 holding COST_NOTE, NOT_COVERED, the unattributed-lead
   footnote, the task-spend footnote, the heatmap legend and the
   scorecard's method paragraph. Nothing else on the page explains method.
3. `(47/84)` coverage: the By-project and Top-tasks cells show the dollar
   value; coverage goes to `title` and one column-header footnote `*
   records with a recorded cost / all records`, stated once.
4. Gains `?project=KEY` (validated like `?state=`: an unknown key gets a
   note) so the project page's one-line summary has somewhere to link;
   with the filter set, the page shows that project's per-day chart,
   breakdown tables and heatmaps (what `/p/{key}`'s usage section is
   today), and names the filter as `project: NOVA ✕` (L7).

### 4.8 `/p/{key}/about`, `/d/{project}/{path}`

1. Meta lines per L5 (`version 1 · dana, 13 h ago`).
2. Drop the about page's "back to KEY" line (the H1 already links the
   project).

Nothing else; these pages are right.

### 4.9 `/research*`

Already the house pattern (L2/L4/L7 throughout). Two nits for whoever next
touches them: truncate run URLs with `title`; the "page N is past the last
page" notice links to page 1. Not filed as a task.

## 5. Ruled out

- **A client-side framework migration / client router.** The complaint is
  presentation, not architecture; the embedded-data Svelte shells render
  fine and keep CSP strict (no `connect-src` widening beyond the
  overview's poll). Reopen only if a page needs interaction that
  server-round-trip GET forms cannot express (none in §4 does).
- **Write actions in the UI beyond answering** (task edits). When this was
  written, the UI was read-only with one authenticated exception:
  answering, by answer token (AB-2529) or by the signed-in session
  (AB-3948). More writes mean auth, CSRF and audit decisions out of scope
  for a presentation redesign. Q3 asked the owner whether accept/decline
  was wanted; the owner asked for it, and AB-5906 added Accept and Decline
  for a signed-in session (`docs/design.md`, "Intake gate"). Other writes
  stay out.
- **Client-side tables (sort/filter in JS).** Sorting/filtering stays in
  the URL (L7) so views are shareable and the server stays the one source
  of ordering. Reopen for a table that demonstrably needs re-sorting
  in-page (none found).
- **Removing the board in favour of the stage view.** `docs/pipeline.md`
  section 7 keeps the board for operators, and the owner's answer keeps it
  one click away; this proposal styles it, not replaces it. Reopen if the
  owner stops using the board once the stage view is the default.
- **Per-page custom CSS beyond theme.css.** The theme's tokens cover
  everything in §4; new classes (`.method`, `.meta`) are shared rules in
  theme.css, keeping the no-hex-outside-theme test meaningful. Reopen for
  a page that needs a rule no other page could share.
- **A project filter on `/inbox`.** The inbox is the fleet's owner queue
  and is short once leads leave it; the overview's "Needs you" reason
  links to it unfiltered. Reopen if the owner runs enough projects that
  the inbox needs scrolling.

## 6. Owner questions (to file as ask_owner on AB-3999)

`ask_owner` lets the owner give another answer by default, so no option
says "other". Each option's id is in backticks.

**Q1 — inbox scope.** "The redesign moves the Leads section (and the
project pages' Clients tables) to a new `/leads` page, leaving the inbox
to questions, to-dos, intake and problems (docs/web-ui-redesign.md §4.3,
§4.4). OK?" Options: `move-leads` — yes, move it to `/leads`;
`badges-only` — keep leads on the inbox, compressed to the state badges
only. Recommendation: `move-leads` — the inbox is the page the owner
polls, and lead operations is a different mode of reading it.

**Q2 — the landing page.** "You chose the stage view as the default
project page. A fleet-wide stage page, `/pipeline`, is planned next. When
it exists, what should `/` show?" Options: `pipeline-home` — `/` becomes
the fleet stage page and the projects table moves to `/projects`;
`table-home` — `/` keeps the slimmed projects table (§4.1) and the stage
page stays at `/pipeline`; `decide-later` — decide after using both for a
week. Recommendation: `decide-later` — `/pipeline` (pipeline.md task 4)
does not exist yet, W2 slims the table either way, and no task waits on
the answer.

**Q3 — accept/decline affordance.** "Proposed tasks can only be accepted
from an MCP client today; the inbox names the tools in one line. Should
the inbox get real accept/decline buttons, authenticated the way answering
is (your sign-in, or the answer token where sign-in is off)?" Options:
`buttons` — yes, add them; `instruction` — no, the one-line instruction is
enough; `later` — after the presentation redesign. Recommendation:
`later` — do the presentation redesign first; the write endpoint is its
own small design.

**Q4 — visual direction.** "The redesign keeps the current theme (type
scale, colours, spacing) and spends its effort on density and
affordances. Do you want a visual change on top?" Options: `keep-theme` —
keep the theme as is; `denser-type` — also tighten the type scale one
step (13px base) for density. Recommendation: `keep-theme` — the theme is
not what the complaint names.

## 7. Implementation tasks

Each task is self-contained; a worker implements it from this document
and its acceptance criteria. Every task that changes `web/` ends with
`scripts/ci-web.sh` passing (it checks the committed `web-dist/` is the
build of the source); every task that changes the server ends with
`cargo test --locked -p autobahn-server` passing. Each adds a CHANGELOG
entry and either a journal entry or a `Journal: not needed` line per
`AGENTS.md`. W1 ships with this proposal.

- **W1 (this change): seed fixture, overview state-count links, task-page
  ages.** `examples/seed_ui_fixture.rs`; Overview per-state count links and
  method `<details>`; task.html L5 ages including History; tests for the
  stamp helpers. Acceptance: audit §Method reproducible; router/vitest
  tests updated; web-dist rebuilt.
- **W2: overview slimmed to its table.** §4.1 items 1-4. Depends on W5
  (the heatmaps and their notes must be on `/usage` before they leave `/`)
  and W6 (the memory activations must be on `/activity` before they
  leave). Acceptance: the table's columns are those of §4.1 item 2 in that
  order; each nonzero state count links to `?state=` and the Inbox count
  to `?proposed=true`, and on the seeded fixture (`seed_ui_fixture`) each
  link's board lists as many tasks as the cell shows (NOVA's Inbox: 25);
  a "Needs you" reason is visible and links to `/inbox`; no heatmap,
  activation table or method paragraph remains on `/`; the overview JSON
  gains `inbox` per row; vitest pins every href and the zero-as-text case.
- **W3: inbox = owner queue; `/inbox/token` per mode; `/leads` page.**
  §4.3 items 1 and 3-6, the disabled flag of item 2, and §4.4. Depends on
  AB-3986 having merged (it owns the slot of §4.3 item 2). The `/leads`
  part (§4.4) needs Q1 answered `move-leads`; the rest does not wait for
  it. With `badges-only`, build no `/leads` page or nav entry: the Leads
  section stays on the inbox, one row per project with its state badge,
  L5 age and no intro. Acceptance: the inbox shows no fixed prose
  except the one accept/decline line, the state lines of §4.3's table,
  and AB-3986's "Waiting on you" intro and needs-conversion line, which
  this task does not change; vitest covers the four rows of §4.3's mode
  table (line text, link target, question forms and action buttons
  enabled or disabled), and a
  signed-in owner's forms are enabled whatever `localStorage` holds;
  `/inbox/token` renders each mode of §4.3 item 6, with the how-to inside
  a closed `<details>` in token mode; with `move-leads`, `/leads` groups by
  state with L5 ages and the nav links it, and router tests cover `/leads`
  and `/leads.json`; `inbox.json`'s `leads` field unchanged.
- **W4: one event-summary function; humanized task history.** §4.5 item
  4, and the function §4.6 item 1 and §4.2 item 7 render. A server-side
  `fn event_summary(kind, &data) -> String` with a summary for every kind
  the server records. Check the list against the code when starting
  (`Service::record`/`record_by` callers, the memory `record` in
  `service/memories.rs`, and the lease and lead events in
  `service/tasks.rs` and `service/leads.rs`); on 2026-12-29 it was:
  `task_created`, `task_claimed`, `task_released`, `task_completed`,
  `task_updated`, `task_accepted`, `progress`, `handoff_written` (keeps
  today's title + left-to-do rendering), `attempt_recorded`,
  `attempt_reviewed`, `attempt_selected`, `lease_expired`, `lease_broken`,
  `lease_renewed`, `group_created`, `group_abandoned`, `group_jobs_added`,
  `lead_claimed`, `lead_released`, `lead_expired`, `lead_forced`,
  `lead_alert_raised`, `lead_alert_cleared`, `owner_question_asked`,
  `owner_answered`, `owner_answer_applied`, `owner_question_withdrawn`,
  `doc_written`, `journal_synced`, `project_created`, `project_updated`,
  `project_renamed`, `project_merged`, `workstream_created`,
  `workstream_updated`, `customer_created`, `memory_created`,
  `memory_accepted`, `memory_activated`, `memory_verified`,
  `memory_flagged_stale`, `memory_retracted`, `memory_superseded`,
  `model_changed`, `training_changed`, `training_opt_in_changed`,
  `usage_backfilled`. A kind not in the list reads as its name in words
  (L6), never as JSON. `/t/{ref}` History renders it with the JSON in a
  `<details>` on the row. Acceptance: a table-driven test pins one summary
  per listed kind and the fallback for an unknown kind; no History cell
  shows JSON outside a `<details>`; the summary is exposed on the event
  rows of `/activity.json` and `/p/{key}` data (field `summary`) for W6
  to render.
- **W5: `/usage` as the spend page; project page usage becomes one line.**
  §4.7 items 1-4, §4.2 item 6. Owns moving the heatmaps and all method
  notes onto `/usage`. Acceptance: `/usage?project=NOVA` shows only NOVA
  and names the filter with a clear link (L7), an unknown key shows a
  note; the heatmaps render on `/usage`, with and without the filter;
  method text appears exactly once on `/usage`, inside a closed
  `<details>`; `/p/NOVA`'s usage section is one line + link; router tests
  pin the param and an unknown key.
- **W6: `/activity` summaries, window links, `?project=`, day groups,
  memory activations; project page recent activity.** §4.6 items 1-6,
  §4.2 item 7. Depends on W4. Acceptance: every Detail cell is W4's
  summary with the JSON in a `<details>`; When is L5; window links offered
  (6 h-30 d, current bold); `?project=` filters server-side and renders as
  an L7 form, an unknown key shows a note; events group under day
  headings; memory activations list on `/activity`; `/p/{key}` shows the
  last 5 events as summaries and links `/activity?project=KEY`; router
  tests pin both params.
- **W7: project page lead line, board filter row, unshowable-combination
  note, Inbox column rows, workstream links.** §4.2 items 1-5. Depends on
  W3 (`/leads` must exist to link), AB-4045 (so the filter row sits on
  the board view, and the Alignment rule holds) and the answer to Q1. With
  `badges-only`, the Lead line links to `/inbox` and the Clients table
  stays on the project page. Acceptance, for `move-leads`: the Lead
  section is one line (alert-styled when a needed lead has no capable
  client) and the Clients table is gone from the page; the filter form
  round-trips `?ws=` and `?state=`, a workstream alone stays on the board,
  `Clear` links `?view=board`, and `Inbox only` links `?proposed=true`
  alone; `?proposed=true&ws=X` and
  `?proposed=true&state=ready` render the note of §4.2 item 3 with its two
  links; Inbox cards are one line with no priority tag; the Workstreams
  Open count links `?view=board&ws=slug` and Done is text; router tests pin
  the note and the links.
- **W8: task page meta line + usage one-liner.** §4.5 items 2-3.
  Acceptance: the metadata table is a single meta line with L5 times; the
  Usage section renders the one-line summary with the tables and the note
  in a closed `<details>`; `tests/web.rs` pins, on the rendered page, the
  age of a task created days ago, a live lease as "expires in" and a lapsed
  one as "expired … ago" (today only the helpers are tested).
- **W9: document ages.** §4.8 items 1-2 and §4.2 item 8. Acceptance: the
  about and doc pages' meta lines and the project page's Docs `Updated
  by` cells show L5 ages with the instant in `<time datetime>`; the about
  page has no "back to KEY" line; vitest updated.

Dependencies: W4 before W6; W5 and W6 before W2; W3 and AB-4045 before W7;
W3 after AB-3986; W7 and W3's `/leads` part after the answer to Q1. The
rest are independent. AB-4045 and pipeline.md task 4 build in this language
(L2/L4/L5 rows, `stage_detail` as the row's detail). `docs/pipeline.md`
also plans usage by stage on the project page (AB-4048), which W5 cuts to
one line: whichever comes second puts the by-stage figures on
`/usage?project=KEY`.

| Spec | Task |
| --- | --- |
| §4.1 items 1-4 | W2 (the interim step: W1) |
| §4.2 items 1-5 | W7 |
| §4.2 item 6 | W5 |
| §4.2 item 7 | W6 (summary from W4) |
| §4.2 item 8 | W9 |
| §4.3 items 1, 3-6 | W3 |
| §4.3 item 2 | AB-3986 (its disabled flag: W3) |
| §4.4 | W3 |
| §4.5 item 1 | W1 |
| §4.5 items 2-3 | W8 |
| §4.5 item 4 | W4 |
| §4.6 items 1-6 | W6 (summary from W4) |
| §4.7 items 1-4 | W5 |
| §4.8 items 1-2 | W9 |
| §4.9 | not filed |
