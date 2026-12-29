---
status: shipped
opened: 2026-12-29
updated: 2026-12-29
task: AB-3999
branch: task/ab-3999
prs: []
---

# Web UI audit and redesign: density, hierarchy, affordances

## Goal

The owner (2026-12-29, verbatim intent on AB-3999): the web UI is "pretty
clunky... a lot of expository text and presents information in weird ways
where there feels like there's a lot of nothing. It's hard to parse
at-a-glance and many interactions have strange (or are lacking) affordances
to make them obvious." Deliverables: a heuristic audit of every routed page
against that complaint, and a redesign proposal concrete enough that each
implementation task needs no further design.

## What landed in this change

- **A reproducible fixture**:
  `crates/autobahn-server/examples/seed_ui_fixture.rs` seeds a SQLite file
  through the public service calls with generic data at realistic volume
  (one project with ~150 open tasks, live leases and one expired lease, a
  held lead,
  parked experiments with `autobahn-park:` lines, open and answered owner
  questions, proposed tasks, research flags, attempts/reviews with usage,
  a failed notification, 45 days of history under a manual clock ending at
  the real now). `serve` sweeps the expired lease and clears the seeded
  lead alert at startup, so the served pages show neither; the example's
  comments and the audit's Method say so. Every page was audited against
  this database, rendered: the askama pages as served HTML, the Svelte
  pages via `@testing-library/svelte` on the servers' embedded JSON.
- **The audit**: `docs/web-ui-audit.md`. Per routed page, ranked findings
  in the form (current rendering, why it fails, the fix). Three repeated
  failure patterns carry most findings: P1 fixed method prose on data
  pages (~145 words on `/`, 157 words of standing instructions on
  `/inbox`); P2 counts and badges the reader cannot act on (overview state
  counts are dead text, badge reasons are hover-only); P3 machine output
  as primary content (RFC 3339 timestamps where `rel_age` belongs, raw
  event JSON as the Detail cell on three pages).
- **The proposal**: `docs/web-ui-redesign.md`. One question per page
  (§2), a nine-rule layout language (§3, L1-L9) that AB-3996's stage
  views (AB-4045, `docs/pipeline.md` task 4) are expected to build in,
  per-page target renderings (§4), ruled-out options (§5), four ask_owner
  questions (§6: inbox scope, landing page, accept/decline affordance,
  visual direction), and nine implementation tasks W1-W9 with acceptance
  criteria and a table assigning every §4 item to one task (§7).
- **Prototypes of the language** (W1), small enough to review:
  - `/t/{ref}` (askama): every time on the page, History included,
    renders as a relative age in `<time datetime>` with the RFC 3339
    instant also in `title`; a lease past its expiry reads "expired …
    ago"; durations humanized (rule L5); `templates/web/task.html`,
    `src/web/mod.rs`, with table tests of `stamp_until`, `stamp_rfc`,
    `fmt_duration` and the lease's past/future split.
  - `/` (Svelte): the per-state count cells (Backlog, Ready, In progress,
    Review, Blocked) link to `?state=` (rule L4) and the heatmap/cost
    method paragraphs collapse into one `<details>` (rule L3);
    `web/src/pages/Overview.svelte`, `web-dist/` rebuilt.

## Decisions

- **Audit against a seeded, served database, not source reading.** Density
  problems (the Inbox column's 25 identical proposal cards, the empty
  365-day heatmaps) only show at volume. The fixture is a committed
  example so the audit is repeatable; it refuses to overwrite an existing
  file. Rendering Svelte with the real embedded JSON gives the browser's
  output byte-for-byte without a browser.
- **Presentation only; the architecture stays.** Embedded-data Svelte
  shells + askama, URL-parameter filtering, read-only except answering.
  Ruled-out alternatives and reopen conditions in
  `docs/web-ui-redesign.md` §5.
- **Defer the project page's body to AB-3996** (`docs/pipeline.md`,
  merged in #310): the owner chose its stage view as the default project
  page (answers on branch `task/ab-4044`, section 10); this redesign
  specifies the language it lands in and compresses what surrounds it.
  Every count link here targets the board, so the redesign asks AB-4045
  for one rule: `?state=` or `?proposed=` with no `?view=` renders the
  board (`docs/web-ui-redesign.md`, Alignment).
- **Overview Proposed and Research flags counts stay text.** A T2 review
  found both linked to `?proposed=true`, which lists both kinds together
  (25 on the fixture against 18 and 7), so neither link showed what its
  count counted. Rule L4 now says a count links only to a list of exactly
  what it counts, else stays text; W2 replaces the two columns with one
  Inbox count (the brief's `inbox.tasks`) that does match the list.
  Adding a flags-only board filter was ruled out as a server change for a
  column W2 removes. Reopen if the owner wants flags and other proposals
  counted apart on `/`.
- **The inbox's answer state keys on the sign-in mode, not on a stored
  token.** Main gained OIDC sign-in (AB-3948, #316): with sign-in
  configured the inbox deletes any stored token and answers by session
  cookie, so a "no token, disable the forms" rule would lock out a
  signed-in owner. `docs/web-ui-redesign.md` §4.3 specifies the three
  modes for `/inbox` and `/inbox/token`.
- **Leave the inbox's Unstructured/to-dos slot alone**: AB-3986 (in
  flight on `task/ab-3986`) replaces it with "Waiting on you" and a
  needs-conversion line; W3 depends on it and leaves both renderings
  alone.
- **Taste calls go to the owner as structured questions**, not prose:
  `docs/web-ui-redesign.md` §6, to be filed with ask_owner on AB-3999.

## Ruled out

See `docs/web-ui-redesign.md` §5 (framework migration, UI writes beyond
answering, client-side table state, replacing the board, per-page CSS, a
project filter on `/inbox`), each with a reopen condition.

## Left to do

- File the §6 owner questions and the W2-W9 tasks (drafted with
  acceptance criteria in `docs/web-ui-redesign.md` §7).
- W2-W9 themselves, in the dependency order of §7.

## Verification

- `cargo run -p autobahn-server --example seed_ui_fixture -- ui-fixture.db`
  then `autobahn-server --db ui-fixture.db serve` reproduces the audit's
  pages.
- `cargo test --locked --workspace` (templates changed), `npm run ci` in
  `web/` (Overview changed, web-dist rebuilt): results recorded in the
  pull request.
