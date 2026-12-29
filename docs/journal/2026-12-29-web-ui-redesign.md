---
status: open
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
  (one project with ~150 open tasks, live and expired leases, a held lead,
  parked experiments with `autobahn-park:` lines, open and answered owner
  questions, proposed tasks, research flags, attempts/reviews with usage,
  a failed notification, 45 days of history under a manual clock ending at
  the real now). Every page was audited against this database, rendered:
  the askama pages as served HTML, the Svelte pages via
  `@testing-library/svelte` on the servers' embedded JSON.
- **The audit**: `docs/web-ui-audit.md`. Per routed page, ranked findings
  in the form (current rendering, why it fails, the fix). Three repeated
  failure patterns carry most findings: P1 fixed method prose on data
  pages (~175 words on `/`, ~175 words of standing instructions on
  `/inbox`); P2 counts and badges the reader cannot act on (overview state
  counts are dead text, badge reasons are hover-only); P3 machine output
  as primary content (RFC 3339 timestamps where `rel_age` belongs, raw
  event JSON as the Detail cell on three pages).
- **The proposal**: `docs/web-ui-redesign.md`. One question per page
  (§2), a nine-rule layout language (§3, L1-L9) that AB-3996's pipeline
  view is expected to build in, per-page target renderings (§4),
  ruled-out options (§5), four ask_owner questions (§6: inbox scope,
  landing page, accept/decline affordance, visual direction), and eight
  implementation tasks W1-W8 with acceptance criteria (§7).
- **Prototypes of the language** (W1), small enough to review:
  - `/t/{ref}` (askama): every timestamp renders as a relative age with
    the RFC 3339 instant in `title`, durations humanized (rule L5);
    `templates/web/task.html`, `src/web/mod.rs`.
  - `/` (Svelte): per-state count cells link to the filtered board
    (`?state=`, `?proposed=true`; rule L4) and the heatmap/cost method
    paragraphs collapse into one `<details>` (rule L3);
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
- **Defer the project page's body to AB-3996** (`docs/pipeline.md`): the
  pipeline view is the accepted answer to "where does work stand"; this
  redesign specifies the language it lands in and compresses what
  surrounds it, so the two changes compose instead of fighting.
- **Leave the inbox's Unstructured/to-dos slot alone**: AB-3986 (in
  flight) owns it.
- **Taste calls go to the owner as structured questions**, not prose:
  `docs/web-ui-redesign.md` §6, to be filed with ask_owner on AB-3999.

## Ruled out

See `docs/web-ui-redesign.md` §5 (framework migration, UI writes beyond
answering, client-side table state, replacing the board, per-page CSS),
each with a reopen condition.

## Left to do

- File the §6 owner questions and the W2-W8 tasks (drafted with
  acceptance criteria in `docs/web-ui-redesign.md` §7).
- W2-W8 themselves, after owner answers where one is named.

## Verification

- `cargo run -p autobahn-server --example seed_ui_fixture -- ui-fixture.db`
  then `autobahn-server --db ui-fixture.db serve` reproduces the audit's
  pages.
- `cargo test --locked --workspace` (templates changed), `npm run ci` in
  `web/` (Overview changed, web-dist rebuilt): results recorded in the
  pull request.
