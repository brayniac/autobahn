---
status: shipped
opened: 2026-12-17
updated: 2026-12-17
task: AB-577
branch: task/ab-577
prs: []
commits: [0b5f4459]
---

# Research portal AB-577b: `autobahn-server` paper detail, digest, and feedback Svelte pages

Related:
- [docs/research-portal.md](../../docs/research-portal.md) (Sections 2.3, 3.1–3.4, 4.1–4.3, 6 item 5)
- [Research portal in the autobahn web UI: design](2026-12-16-research-portal-design.md)
- [Research portal AB-577a: `researcher serve` paper detail, digest, and feedback JSON endpoints](2026-12-16-research-portal-ab-577a-api.md)
- [Research portal P2a: `autobahn-server` `--researcher-url`, `ResearchClient`, batch task join, nav tab, `/research` and `/research/day` Svelte pages](2026-12-16-research-portal-p2a.md)
- [Research portal P2b: `autobahn-server` `/research/papers` Svelte page](2026-12-17-research-portal-p2b.md)

## Goal

Implement Step `AB-577b` of the unified research portal (`docs/research-portal.md`
Section 6 item 5) in `crates/autobahn-server`: mount `/research/papers/{*id}`,
`/research/digest`, and `/research/feedback` alongside their `.json` siblings,
link paper titles across `/research`, `/research/day/{date}`, `/research/papers`,
and `/research/digest` to `/research/papers/{id}` beside external arXiv links
(including old-style IDs like `cs/0701001`), join live `autobahn` task status and
open `research-flag` inbox counts linking directly to `/t/{ref}` and
`/p/{key}?proposed=true` with no unauthenticated web feedback form, preserve
`CSP` (`form-action 'none'`), and cover with router, cross-crate contract, and
vitest/`dist.test.ts` tests.

## What landed

- **`ResearchClient` wire types, query structs, and endpoints**
  (`crates/autobahn-server/src/web/research_client.rs`):
  - Added `research_paper_url` (strictly validated with unversioned
    `validate_arxiv_id`, supporting old-style `cs/0701001` and returning `None`
    on malformed IDs).
  - Added local `#[serde(default)]` wire deserializers (`PaperDetailWire`,
    `DigestWire`, `FeedbackWire` and nested structs; `DigestItemWire::current_prompt`
    defaulting to `true`), typed query structs (`DigestQuery`, `FeedbackQuery`),
    and `ResearchClient::{paper_detail, digest, feedback}` using `SHORT_TIMEOUT`
    (`5 s`) and mapping upstream `404 not_found` to `ResearchError::NotFound`
    and `404 unknown_route` / non-JSON `404` to `ResearchError::NotImplemented` (`501`).
- **Routes, builders, live joins, and defense-in-depth post-filtering**
  (`crates/autobahn-server/src/web/{mod,research,app}.rs`):
  - Conditionally mounted `/research/papers/{*id}`, `/research/papers.json/{*id}`,
    `/research/digest`, `/research/digest.json`, `/research/feedback`, and
    `/research/feedback.json` only when `--researcher-url` is configured.
  - Added Rust-validated `paper_href` on `ResearchFlagRow`, `ResearchPaperRow`,
    `ResearchPaperDetailMeta`, `ResearchDigestItem`, and
    `ResearchNotRelevantReasonItem`.
  - Joined live task triage status (`Service::task_states_by_refs`) on Paper
    detail (`posted` and `feedback`), Digest (`items`), and Feedback
    (`not_relevant_reasons`), and live open `research-flag` counts
    (`Service::open_flags_by_project`) on Feedback (`open_flags`, `inbox_href`,
    deduplicated `total_open_flags`).
  - Enforced confirmed-first, open-second, rejected-last digest ordering in
    `research_digest_data` with derived `feedback_state` (`confirmed`, `rejected`,
    `open`, `not_posted`), incorporating live task triage state (`accepted` /
    `declined`) when recorded `feedback` has not synced yet.
  - Enforced expanded `--ui-exclude-project` aliases upstream, existence-probing
    parity on `?project=` for `/research/digest` and `/research/feedback`, and
    defense-in-depth post-filtering across verdicts, posted rows, feedback rows,
    digest items, feedback profile rows (recomputing `totals` whenever hidden
    profiles are dropped), and `not_relevant_reasons`.
  - Added `ts-rs` view structs in `web/app.rs` and regenerated
    `web/src/lib/types/api.ts`.
- **Svelte UI, helpers, theme, and `web-dist/`**
  (`web/research-{paper,digest,feedback}.html`,
  `web/src/research-{paper,digest,feedback}.ts`,
  `web/src/pages/Research{Paper,Digest,Feedback}.svelte`,
  `web/src/pages/Research{,Day,Papers}.svelte`,
  `web/src/lib/{ResearchNav.svelte,research.ts}`,
  `web/src/theme.css`, `web/vite.config.ts`, `crates/autobahn-server/web-dist/`):
  - Added `Digest` and `Feedback` links to `ResearchNav.svelte`.
  - Linked paper titles across `/research`, `/research/day/{date}`,
    `/research/papers`, `/research/digest`, and `/research/feedback` to
    `/research/papers/{id}` while keeping external `arXiv` links
    (`rel="noopener noreferrer"`) beside them.
  - Built `ResearchPaper.svelte` (metadata, abstract, mirror status, current +
    collapsible historical verdicts, posted tasks and feedback with
    `ResearchTaskCell`, zero `<form>` elements), `ResearchDigest.svelte` (plain
    `<a href>` date/pending links + CSP-safe `onsubmit` filter bar, confirmed
    first, `.card.dimmed` on rejected items, `ResearchTaskCell`), and
    `ResearchFeedback.svelte` (CSP-safe `onsubmit` filter bar, precision &
    volume table with live inbox links to `/p/{key}?proposed=true`, recall
    samples, capped `not_relevant_reasons`, no web feedback form).
  - Kept `CSP` (`form-action 'none'`) unchanged and zero `{@html}`; added
    token-only layout rules in `web/src/theme.css` and rebuilt `web-dist/`.
- **Tests & Docs**
  (`crates/autobahn-server/tests/research_portal.rs`,
  `crates/researcher/tests/portal_contract.rs`,
  `web/test/research.test.ts`, `web/test/dist.test.ts`,
  `docs/design.md`, `CHANGELOG.md`):
  - Added router tests covering unmounted `401`/`404`, Host `403`, POST `405`,
    old-style IDs (`cs/0701001`), `404 not_found` vs `unknown_route` -> `501`,
    confirmed-first digest ordering, live open flag counts & deduplication,
    expanded `exclude_projects` aliases + probing parity + post-filtering, and
    local `400` validation split HTML vs JSON.
  - Extended cross-crate `portal_contract` against in-process
    `researcher::stream::Server` plus older/newer wire payload fixtures for
    `PaperDetailWire`, `DigestWire`, and `FeedbackWire`.
  - Added vitest component + helper tests for `ResearchPaper`, `ResearchDigest`,
    and `ResearchFeedback`, title + arXiv link assertions on `Research`,
    `ResearchDay`, and `ResearchPapers`, and `dist.test.ts` shell checks.

## Decisions (and why)

- **Construct `paper_href` (`/research/papers/{id}`) in Rust via
  `research_paper_url`**: mirrors `arxiv_abs_url`, enforces unversioned
  `validate_arxiv_id` syntax (supporting old-style `cs/0701001`), and guarantees
  malformed upstream IDs produce `null` instead of broken or unsafe internal
  links.
- **Derive `feedback_state` live-first and sort digest items in `autobahn-server`**:
  upstream `researcher.db` syncs `feedback` hourly and inserts once per
  `task_ref`, so checking live `live_task.status` (`accepted` / `declined`)
  first before falling back to `feedback.answer` ensures freshly triaged and
  reopened flags immediately move into the confirmed (first) or rejected (last,
  dimmed) bucket. Sorting by `(bucket, verdict_rank, Reverse(submitted_day))`
  with Rust's stable sort preserves strong-before-weak and newest-submitted
  ordering even when live triage promotes or demotes an item across buckets.
- **Deduplicate visible project keys when summing `total_open_flags` and
  recompute `totals` when post-filtering drops hidden profiles**: prevents
  double-counting when two profiles map to one autobahn project and prevents
  hidden profile counts from leaking through upstream `totals` if an older
  `researcher` ignores `exclude_projects`.
- **Keep `hidden_profile_names` task-ref inference scoped to unmapped profiles
  (`project.is_none()`) in `research_paper_detail_data` and
  `research_feedback_data`**: if a visible profile has a stray row whose
  `task_ref` merged into a hidden project, only that row is dropped (omitting a
  `not_relevant_reasons` group if all its items are dropped) rather than hiding
  the visible profile's other verdicts and stats, while an unmapped hidden
  profile inferred from its `task_ref` is stripped everywhere.

## Ruled out

- **Unauthenticated web feedback form (`source = 'web'`)**: dropped per
  `docs/research-portal.md` Section 5 and Section 6 item 5; flag triage stays
  in `autobahn`'s proposed-task inbox with authenticated actor identity via
  direct `/t/{ref}` and `/p/{key}?proposed=true` links. Reopen only if unmapped
  profiles with no autobahn project require browser-based labelling.
- **Relaxing `form-action 'none'` in `web::CSP`**: ruled out per
  `docs/research-portal.md` Section 3.4; filter bars use `onsubmit` +
  `event.preventDefault()` + `URLSearchParams` + `window.location.assign(...)`.

## Verification

- Gates:
  - `cargo fmt --all -- --check`: pass
  - `cargo clippy --locked --workspace --all-targets -- -D warnings`: pass
  - `cargo test --locked -p autobahn-server`: pass
  - `cargo test --locked -p researcher`: pass
  - `./scripts/ci-web.sh`: pass (eslint, prettier, svelte-check, 205 vitest
    tests, vite build diff against `web-dist/`)
- Mutation checks (15 targeted mutations applied individually, each observed
  red before restoration):
  - Bypassing `validate_arxiv_id` on both the route handler and
    `ResearchClient::paper_detail` failed
    `paper_detail_route_joins_live_tasks_supports_old_style_ids_enforces_exclude_projects_and_maps_404_vs_501`.
  - Mapping `404 not_found` to `NotImplemented` in `map_error_response` failed
    `paper_detail_route_...`.
  - Removing `task_ref_is_hidden` on `posted` in `research_paper_detail_data`
    failed `paper_detail_route_...`.
  - Removing confirmed-first `bucketed.sort_by_key` in `research_digest_data`
    failed `digest_route_orders_confirmed_first_joins_live_tasks_validates_and_enforces_exclude_projects`.
  - Allowing `mode=pending` with `date` in `parse_digest_query` failed
    `digest_route_...`.
  - Skipping hidden-project probing parity in `research_digest_data` failed
    `digest_route_...`.
  - Removing project deduplication on `total_open_flags` in
    `research_feedback_data` failed
    `feedback_route_joins_live_open_flags_and_tasks_validates_and_enforces_exclude_projects`.
  - Skipping `totals` recomputation when hidden profiles are dropped in
    `research_feedback_data` failed `feedback_route_...`.
  - Removing `MAX_REASONS_LIMIT` cap in `parse_feedback_query` failed
    `feedback_route_...`.
  - Mounting `/research/digest` unconditionally when `researcher_url` is unset
    failed `unmounted_when_researcher_url_unset_and_mounted_when_set`.
  - Bypassing `validate_arxiv_id` in `research_paper_url` failed
    `papers_route_...`.
  - Removing `class:dimmed={item.feedback_state === "rejected"}` in
    `ResearchDigest.svelte` failed `web/test/research.test.ts`.
  - Removing `event.preventDefault()` in `ResearchDigest.svelte` failed
    `web/test/research.test.ts`.
  - Dropping `row.inbox_href` link in `ResearchFeedback.svelte` failed
    `web/test/research.test.ts`.
  - Removing `crates/autobahn-server/web-dist/research-digest.html` failed
    `web/test/dist.test.ts`.

## Left to do

Remaining portal phases in `docs/research-portal.md` Section 6:
- `AB-576`: `runs` table, `/api/v1/runs`, and Runs/Mirror section on `/research`.
- Operational follow-up: set `AUTOBAHN_RESEARCHER_URL` in `/etc/autobahn/server.env`
  and update crate READMEs.
