---
status: shipped
opened: 2026-12-10
updated: 2026-12-10
task: AB-167
branch: task/ab-167
prs: []
---
# Web UI: `/p/KEY/about` and `/d/KEY/path` on the Svelte app

## Goal

Port the project summary page and the doc page to the Svelte app, the third
and fourth pages of the migration in
[the Svelte entry](2026-12-10-web-ui-svelte.md) (decision 9). They are the
first pages that insert server-rendered HTML with `{@html}`. Same URLs, same
404 for a hidden or missing project or doc, same content; add JSON endpoints;
delete `templates/web/about.html` and `templates/web/doc.html`.

## What shipped

- `src/web/app.rs`: `AboutData` (`key`, `name`, `summary_html`) and
  `DocData` (`title`, `project`, `path`, `version`, `updated_by`,
  `updated_at`, `html`), in `bindings()`; `api.ts` regenerated.
- `src/web/mod.rs`: `about_data` and `doc_data` hold what the askama
  handlers did (`Hidden::project`, `read_doc`, `markdown::render`). Each page
  and its JSON endpoint call the same function. `AboutPage`, `DocPage` and
  the two templates are gone.
- Routes: `/p/{key}/about.json` and `/d.json/{project}/{*path}`.
- `web/about.html`, `web/doc.html`, `web/src/{about,doc}.ts`,
  `web/src/pages/{About,Doc}.svelte`, the Vite entries, rebuilt `web-dist/`.
- `{@html}` appears on one line in each of `About.svelte` and `Doc.svelte`,
  each preceded by `eslint-disable-next-line svelte/no-at-html-tags` and a
  comment saying the HTML is `markdown::render` output. The rule stays an
  error everywhere else. `web/test/markdown.test.ts` fails if `{@html}`
  appears in any other `.svelte` file or without that exception on the line
  before.

## Decisions

- Sanitising stays in Rust (`markdown::render`: raw HTML escaped, `javascript:`
  and other schemes replaced by `#`, images turned into links). The page does
  not sanitise again, because a second sanitiser in the browser would be a
  second definition of "safe" to keep in step. Router test
  `markdown_with_script_or_onerror_reaches_the_json_sanitised` checks the
  shell and both JSON endpoints for a doc and a summary containing `<script>`,
  `<img onerror=>` and a `javascript:` link: none survives as markup.
- The doc JSON route is `/d.json/{project}/{*path}`, not `/d/{project}/{*path}.json`.
  A doc path may end in `.json`, and a wildcard route cannot tell the
  suffix from the name. Reopen if doc paths are restricted.
- The `.md` styles come from `theme.css` unchanged; the component wraps the
  HTML in `<div class="md">`.
- The shell `<title>` is the static "About · autobahn" or "Doc · autobahn";
  the previous pages put the project or doc title in it. Setting it from the
  data in the browser is not done here. Reopen if a tab title matters.

## Verification

- `scripts/ci-web.sh` passes: eslint, prettier, svelte-check, vitest, build,
  `web-dist` matches.
- `cargo test --workspace --all-targets --locked`, clippy with `-D warnings`
  and `cargo fmt --check` pass.
- Mutation: `doc_data` with `html: d.body.clone()` (no `markdown::render`)
  fails `markdown_with_script_or_onerror_reaches_the_json_sanitised`.
