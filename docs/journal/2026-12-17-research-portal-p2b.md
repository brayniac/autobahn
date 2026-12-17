---
status: shipped
opened: 2026-12-17
updated: 2026-12-17
task: AB-1232
branch: task/ab-1232
prs: []
commits: [1c1c8e1]
---

# Research portal P2b: `autobahn-server` `/research/papers` Svelte page

Related:
- [docs/research-portal.md](../../docs/research-portal.md) (Sections 2.3, 3.1–3.4, 4.1–4.3, 6 item 3)
- [Research portal in the autobahn web UI: design](2026-12-16-research-portal-design.md)
- [Research portal P2a: `autobahn-server` `--researcher-url`, `ResearchClient`, batch task join, nav tab, `/research` and `/research/day` Svelte pages](2026-12-16-research-portal-p2a.md)
- [Papers list and search page in `researcher serve`](2026-12-15-researcher-papers-page.md)

## Goal

Implement Step P2b of the unified research portal (`docs/research-portal.md`
Section 6 item 3): mount `/research/papers` and `/research/papers.json` in
`crates/autobahn-server` (`web/research-papers.html`,
`web/src/pages/ResearchPapers.svelte`, `ts-rs` bindings, rebuilt `web-dist/`),
join live task status on flagged verdicts via batched
`Service::task_states_by_refs`, enforce `exclude_projects` (including
`none_profiles` and `unjudged_profiles`) plus defense-in-depth post-filtering,
keep CSP (`form-action 'none'`) unchanged via `onsubmit` + `preventDefault()` +
`URLSearchParams` + `window.location.assign`, and cover with router, contract,
vitest, and `dist.test.ts` tests.

## What landed

- **Routes, query parsing, live task join, and post-filtering**
  (`crates/autobahn-server/src/web/mod.rs`,
  `crates/autobahn-server/src/web/research.rs`,
  `crates/autobahn-server/src/web/research_client.rs`,
  `crates/autobahn-server/src/web/app.rs`, `1c1c8e1`):
  - Mounted `/research/papers` and `/research/papers.json` inside `web::router`
    only when `--researcher-url` is configured (staying unmounted -> `401`
    unauth / `404` auth otherwise).
  - Parsed `/research/papers` query strings via `RawQuery`
    (`parse_papers_query`) validating `title` and `author` (trimmed, 200-byte
    cap), `category`, `since`/`until` (`YYYY-MM-DD`, years `1000..=9999`),
    `page` (`>= 1`), `page_size` (`1..=100`, default `50`), and
    `include_categories` (`true | false`), rejecting unknown parameters and
    caller-supplied `exclude_projects` with split HTML `ErrorPage` vs JSON
    `{"error": "..."}` `400` responses.
  - Defaulted `PapersWire::category_matched` to `true` (`default_true`) so
    older upstream payloads omitting the field do not falsely trigger the
    unmatched-category empty state.
  - Joined live task status across all flagged paper verdicts on the page in
    one batched `Service::task_states_by_refs` call (sharing `build_live_task`
    and `task_ref_is_hidden` with `/research` and `/research/day/{date}`).
  - Enforced `exclude_projects` (expanded via
    `Service::hidden_project_keys_and_aliases` for rename and merge aliases)
    upstream and added defense-in-depth post-filtering stripping hidden
    profiles, verdicts (by upstream project, hidden profile name, resolved
    canonical `task_ref` project, or missing `task_ref` project prefix),
    `none_profiles`, and `unjudged_profiles` while keeping public arXiv paper
    rows visible.
  - Constructed external arXiv links in Rust via `arxiv_abs_url`
    (`https://arxiv.org/abs/{validated_id}`, `None` on malformed IDs).
  - Added `ResearchPaperProfile`, `ResearchPaperVerdict`, `ResearchPaperRow`,
    `ResearchPapersQuery`, and `ResearchPapersData` in `web/app.rs` and
    regenerated `web/src/lib/types/api.ts` via `ts-rs`.
- **Svelte UI and `web-dist/`** (`web/research-papers.html`,
  `web/src/research-papers.ts`, `web/src/pages/ResearchPapers.svelte`,
  `web/src/lib/ResearchNav.svelte`, `web/src/lib/ResearchTaskCell.svelte`,
  `web/src/lib/research.ts`, `web/src/theme.css`, `web/vite.config.ts`,
  `crates/autobahn-server/web-dist/`, `1c1c8e1`):
  - Added `Papers` link to `ResearchNav.svelte` alongside `Overview`.
  - Built `ResearchPapers.svelte` with search/filter form (`title`, `author`,
    `category` datalist, `since`, `until`) using CSP-safe `onsubmit` +
    `event.preventDefault()` + `URLSearchParams` + `window.location.assign`
    (resetting `page` to 1; `form-action 'none'` unchanged), plain `<a href>`
    `Clear` and `Previous`/`Next` pagination, collapsible `<details>`
    abstracts, `ResearchTaskCell` live task badges/links, `rel="noopener
    noreferrer"` on external arXiv links, and zero `{@html}`.
  - Added token-only layout rules (`.papers`, `.paper-title`, `.paper-meta`,
    `.abstract`, `.verdicts`) in `web/src/theme.css` (no colour literals) and
    rebuilt `crates/autobahn-server/web-dist/`.
- **Tests** (`crates/autobahn-server/tests/research_portal.rs`,
  `crates/researcher/tests/portal_contract.rs`, `web/test/research.test.ts`,
  `web/test/dist.test.ts`, `1c1c8e1`):
  - Extended router tests with unmounted `401`/`404`, Host `403`, POST `405`,
    filter forwarding, live task joining, expanded `exclude_projects` +
    defense-in-depth post-filtering (profiles, verdicts, merged/missing task
    refs, `none_profiles`, `unjudged_profiles`), malformed arXiv ID handling,
    all `400` validation errors, and upstream error mapping on both HTML and
    `.json`.
  - Extended cross-crate `portal_contract` against an in-process
    `researcher::stream::Server` for `/research/papers` and
    `/research/papers.json` (live tasks, `exclude_projects` including
    `none_profiles`, filters, pagination, unmatched category, and older payload
    `category_matched` default).
  - Added vitest component + helper tests for `ResearchPapers.svelte` (HTML
    escaping, CSP-safe submit, `rel="noopener noreferrer"`, pagination, empty
    states) and `research-papers.html` coverage in `web/test/dist.test.ts`.
- **Docs**: updated `docs/design.md` route tables and `CHANGELOG.md`.

## Decisions (and why)

- **Dedicated `ResearchPaperProfile` without `open_flags`**: `/research/papers`
  only needs visible profile names/projects/titles (matching `/api/v1/papers`);
  avoiding `ResearchProfile` avoids either an unnecessary `open_flags_by_project`
  query on every paper search or a misleading `open_flags: 0` field in
  `/research/papers.json`.
- **Default `PapersWire::category_matched` to `true`**: `#[serde(default)]` on
  `bool` defaults to `false`, which would cause an older upstream payload
  omitting `category_matched` to render `"No stored paper is in that category."`
  when unfiltered results are empty.
- **Keep raw paper cards visible while stripping hidden profiles from
  `verdicts`, `none_profiles`, and `unjudged_profiles`**: matches
  `docs/research-portal.md` Section 4.1 (raw arXiv metadata is public CC0;
  project-specific verdicts and task links are hidden).

## Ruled out

- **Using Axum's `Query<T>` extractor for `/research/papers`**: ruled out for
  the same reason as P2a (`web/research.rs`): default plain-text `400`
  rejections break split HTML `ErrorPage` vs JSON `{"error": "..."}` responses
  and do not reject unknown or caller-supplied `exclude_projects` parameters.
- **Relaxing `form-action 'none'` in `web::CSP`**: ruled out per
  `docs/research-portal.md` Section 3.4; `ResearchPapers.svelte` uses
  `onsubmit` + `event.preventDefault()` + `URLSearchParams` +
  `window.location.assign(...)`.

## Verification

- Gates:
  - `cargo fmt --all -- --check`: pass
  - `cargo clippy --locked --workspace --all-targets -- -D warnings`: pass
  - `cargo test --locked -p autobahn-server`: pass
  - `cargo test --locked -p researcher`: pass
  - `./scripts/ci-web.sh`: pass (eslint, prettier, svelte-check, 184 vitest
    tests, vite build diff against `web-dist/`)
- Mutation checks (12 mutations applied individually and seen red before
  restoration):
  - Skipping `query.exclude_projects = hidden.sorted_keys()` in
    `research_papers_data` failed
    `papers_route_joins_live_tasks_forwards_filters_validates_and_enforces_exclude_projects`.
  - Removing `task_ref_is_hidden` in `map_paper_verdict` failed
    `papers_route_joins_live_tasks_forwards_filters_validates_and_enforces_exclude_projects`.
  - Disabling `keep_profile_name` post-filtering on `none_profiles` /
    `unjudged_profiles` failed
    `papers_route_joins_live_tasks_forwards_filters_validates_and_enforces_exclude_projects`.
  - Bypassing `arxiv_abs_url` validation in `research_papers_data` failed
    `papers_route_joins_live_tasks_forwards_filters_validates_and_enforces_exclude_projects`.
  - Accepting unknown parameters in `parse_papers_query` failed
    `papers_route_joins_live_tasks_forwards_filters_validates_and_enforces_exclude_projects`.
  - Reverting `PapersWire::category_matched` default from `default_true` to
    `false` failed `wire_deserializers_accept_older_payloads_missing_optional_fields`.
  - Mounting `/research/papers` unconditionally when `researcher_url` is unset
    failed `unmounted_when_researcher_url_unset_and_mounted_when_set`.
  - Skipping `Service::task_states_by_refs` in `research_papers_data` failed
    `client_and_server_contract_against_in_process_researcher_serve`.
  - Removing `event.preventDefault()` in `ResearchPapers.svelte` failed
    `web/test/research.test.ts`.
  - Removing `rel="noopener noreferrer"` on the external arXiv link in
    `ResearchPapers.svelte` failed `web/test/research.test.ts`.
  - Keeping `page: data.query.page` instead of resetting `page: 1` on form
    submit in `ResearchPapers.svelte` failed `web/test/research.test.ts`.
  - Removing `crates/autobahn-server/web-dist/research-papers.html` failed
    `web/test/dist.test.ts`.

## Left to do

Unblocks the remaining portal phases in `docs/research-portal.md` Section 6:
- `AB-576`: `runs` table, `/api/v1/runs`, and Runs/Mirror section in
  `Research.svelte`.
- `AB-577b`: `/research/papers/{*id}`, `/research/digest`, and
  `/research/feedback` Svelte views (linking paper titles on `/research/papers`
  to `/research/papers/{id}` alongside the arXiv link).
- Operational follow-up: configure `AUTOBAHN_RESEARCHER_URL` in
  `/etc/autobahn/server.env` and update READMEs.
