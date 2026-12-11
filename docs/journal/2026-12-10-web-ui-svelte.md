---
status: shipped
opened: 2026-12-10
updated: 2026-12-10
task: AB-165
branch: task/ab-165
prs: []
---
# Web UI on Svelte + Vite + TypeScript: build, embedding, first page

## Goal

The owner decided on 2026-12-10 to move the web UI from server-rendered
askama templates to Svelte + Vite + TypeScript with a build step, after
AB-158 merged, migrating page by page behind the same URLs. This entry
records the design and the first slice: the build, the embedding, and
`/inbox` ported end to end as the pattern for the other pages. It follows
[the web UI](2026-12-09-web-ui.md) and
[the usage pages](2026-12-10-web-usage-pages.md); the 2026-12-09 entry's
"no Node toolchain" decision is replaced by this one.

## What shipped

- `web/`: the app. `package.json` and `package-lock.json` (npm), `.nvmrc`,
  `.npmrc` (`engine-strict=true`), `vite.config.ts`, `tsconfig.json`,
  `eslint.config.js`, `.prettierrc`, `svelte.config.js`. One HTML entry
  per page (`web/inbox.html`), its script (`src/inbox.ts`), the page
  component (`src/pages/Inbox.svelte`), the shared header
  (`src/lib/Layout.svelte`), the shared CSS (`src/app.css`, copied from
  `templates/web/base.html`), `src/lib/data.ts` (reads the page's JSON)
  and `src/lib/types/api.ts` (generated). Tests in `web/test/`.
- `crates/autobahn-server/web-dist/`: the committed build.
- `crates/autobahn-server/build.rs`: embeds every file in `web-dist/`.
- `crates/autobahn-server/src/web/app.rs`: serves `/assets/{*file}`,
  fills a page shell with its data (`shell`), and holds the page data
  structs with their ts-rs test.
- `/inbox` is served by the app; `/inbox.json` serves the same data.
  `templates/web/inbox.html` and the `InboxPage` template struct are gone.
- CSP: `style-src 'self' 'unsafe-inline'` (was `'unsafe-inline'`).
- `scripts/ci-web.sh` and the `web` check in `.rack-ci.toml`.
- The header's "read-only" label was `#6b6b6b` on `#1d2733`, 2.83:1. It is
  now `#aab4bf`, 7.19:1, in both `base.html` and `app.css`.

## Decisions (and why)

### 1. Where the app lives

`web/` at the repository root, with `package.json` and `package-lock.json`.
npm, because it ships with Node, so a contributor and the CI script need
nothing beyond the pinned Node, and `npm ci` installs exactly the lockfile.
Every dependency is pinned to an exact version (`--save-exact`).

Node 26.15.0, npm 11.21.3: `.nvmrc` holds `26.15.0`, and `engines` asks for
`^26.15.0` and `^11.21.3`, enforced by `.npmrc` `engine-strict=true`. Node 26
is the active LTS line ("Lithium") as of 2026-12-07 per nodejs.org's
`dist/index.json`. jsdom 31.1.0 needs `^22.22.2 || ^24.15.0 || >=26.0.0`
and vitest 5.1.2 `^22.12.0 || ^24 || >=26`, so 22.18 (installed on the
development Mac) was too old for jsdom in any case.

Versions: svelte 5.60.2, vite 8.4.2, @sveltejs/vite-plugin-svelte 7.3.3,
typescript 6.0.3 (svelte-check 4.7.9 and typescript-eslint 8.75.0 accept
`<6.1`; TypeScript 7.0.2 is out but neither accepts it), eslint 10.16.0,
eslint-plugin-svelte 3.24.1, prettier 3.10.2 with prettier-plugin-svelte
4.2.0, vitest 5.1.2, @testing-library/svelte 5.4.2, jsdom 31.1.0.

`fsevents` (an optional macOS dependency of the file watcher) has an
install script; `allowScripts` in `package.json` denies it. Nothing in the
build or the tests needs it.

Ruled out: pnpm and yarn. Each is a second tool to install on every machine
and on the CI host, for no gain at this size (214 packages). Reopen if the
install time on the pi becomes a problem.

### 2. How the server gets the assets

The built files are committed in `crates/autobahn-server/web-dist/`, and
`build.rs` embeds them. A cargo build reads files only; it never runs Node.

- `build.rs` walks `web-dist/` and writes `$OUT_DIR/web_assets.rs`: one
  `include_bytes!` per file, sorted by path, as `WEB_ASSETS`. It prints
  `cargo:rerun-if-changed=web-dist`, so a rebuilt `web-dist/` is picked up.
  A missing `web-dist/` stops the build with a message saying how to
  restore it.
- `cargo build --locked` and `cargo test --workspace --all-targets --locked`
  need no Node. Checked by running `cargo build` and `cargo test --test web`
  with a `PATH` that has no `node` (see Verification).
- The check that `web-dist/` matches the source is the last step of
  `scripts/ci-web.sh`: it builds into a scratch directory and runs
  `diff -r` against `web-dist/`. It uses `diff`, not `git diff`, because
  rack-ci's source tarball is not a git checkout (`.rack-release.sh` says
  the same).
- Vite puts a content hash in every file name under `assets/`, so
  `/assets/{*file}` answers with `cache-control: public, max-age=31536000,
  immutable`. Content types go by extension (`app::content_type`); a name
  the build does not have answers 404.
- The page shells (`inbox.html`) are not served at their file names; only
  their handlers serve them, filled with data.

Ruled out:

- Building in `build.rs` with Node. Every cargo build would need Node and
  `npm ci` (214 packages, about 140 MB of `node_modules`), including the
  `lint` and `test` checks on the pi target, which has no Node, and a
  contributor changing only Rust. `cargo install` from a source tree would
  need Node too. Reopen if `web-dist/` in git causes more trouble (merge
  conflicts in hashed file names, review noise) than Node in every build
  would.
- A cargo feature or env var that embeds a prebuilt `web-dist/` only when
  set. Without it, the binary has no UI, so `cargo test` either skips the
  page tests or needs Node to build first; the release build would need
  Node; and a binary built without the flag fails at run time instead of at
  build time. Reopen together with the option above.
- `rust-embed`: does the same walk with a proc macro and reads from disk
  in debug builds unless a feature is set. The 60-line `build.rs` adds no
  dependency and behaves the same in debug and release.

Cost of committing: a page change produces a diff in `web-dist/` (the
inbox's script is 39 KB, its CSS 2.7 KB). Two branches that both rebuild
conflict in `web-dist/`; resolve by rebuilding after the merge.

### 3. Routing

One HTML shell per page, no client-side router and no SPA history
fallback. Vite builds each page as its own entry (`build.rollupOptions.input`
in `vite.config.ts`); the server keeps the URL routes it has today and each
handler serves its page's shell.

- Deep links work as they do now: every URL is a server route.
- Status codes stay the handler's. A hidden or missing project answers
  404 from the handler before any shell is served, with the same message
  for both (`Hidden::project`), so a hidden project is absent in the page
  and in its JSON alike. Unknown paths still answer 401 without a token
  (the fallback in `api::router` is unchanged), and `/assets/<name>` for a
  name the build lacks answers 404.
- Links between pages are plain `<a href>`, so ported pages and askama
  pages link to each other during the migration.

Ruled out: an SPA with a history fallback. The fallback would answer 200
with the shell for every path, so a hidden project's page would answer 200
and then fail in the browser, and unknown paths would no longer answer 401.
It also needs a client router. Reopen if pages need client-side navigation
that keeps state between them.

### 4. Data

The shell embeds the page's data. The handler builds a struct, serializes
it with `safe_json` (`<`, `>` and `&` written as `\u003c`, `\u003e`
and `\u0026`), and `app::shell` puts it in
`<script type="application/json" id="autobahn-data">…</script>` where the
built shell has its `<!--autobahn:data-->` comment. `src/lib/data.ts`
`pageData()` parses it. Each page also has a `.json` endpoint
(`/inbox.json`) served by the same function, under the same Host check,
with hidden projects removed server-side before serialization.

Why embedding and not `connect-src 'self'` with `fetch`:

- The page's status code is the data's. With a fetch, the shell would
  answer 200 for a hidden project and the 404 would only reach the
  script.
- One request per page and no loading state.
- The CSP keeps `connect-src` at `'none'`, as the owner set it for the
  usage pages, which already embed their data in an attribute.

A JSON `<script>` element is a data block: the browser does not run it, so
`script-src 'self'` does not apply to it, and the escaping keeps a title
from closing the element (unit test `the_shell_escapes_the_data_and_fills_the_marker`,
router test `a_proposed_title_with_html_reaches_the_inbox_escaped`).

Reopen if a page needs to refresh without a reload; it would then need
`connect-src 'self'`.

The JSON shapes are defined once, as the Rust structs in `src/web/app.rs`.
`web/src/lib/types/api.ts` is generated from them by ts-rs 12.0.1 (a
dev-dependency, so it is not in the release binary; the derive is
`#[cfg_attr(test, derive(ts_rs::TS))]`). The unit test
`ts_bindings_are_current` compares the file with what ts-rs generates and
fails when they differ; `UPDATE_TS_BINDINGS=1 cargo test -p autobahn-server
--lib ts_bindings` rewrites it. ts-rs is configured to emit 64-bit integers
as `number`, which is what `JSON.parse` returns. svelte-check then checks
the components and the test fixtures against the types.

Ruled out:

- typeshare: needs its own CLI installed to generate, a second tool on
  every machine.
- A hand-written schema with a test: the TS side would have to be written
  and updated by hand for every page; ts-rs generates it and the test only
  compares.

### 5. CSP

Checked on the built inbox (`web-dist/assets/inbox-*.js`):

- Vite emits `<script type="module" crossorigin src="/assets/…">` and a
  `<link rel="stylesheet">`; no inline script. The modulepreload polyfill
  is bundled into the entry script, not inlined. Dynamic imports load from
  `/assets/`, allowed by `script-src 'self'`; the inbox has none.
- `grep -o 'eval(\|new Function'` on the script finds nothing. Svelte uses
  `innerHTML` to build its templates from compiled, static strings; the CSP
  does not restrict that (no Trusted Types).
- Svelte's styles: the Vite plugin extracts component and imported CSS into
  a `.css` file, which needs `style-src 'self'`, now added. Svelte injects
  a `<style>` element only for transitions and animations, which no page
  uses; that would need `'unsafe-inline'`, which is still allowed for the
  askama pages' inline `<style>`.
- Headless Chrome rendered `/inbox` from the router under the real CSP, and
  its log had no CSP message (Verification).

When the last askama page is ported, `'unsafe-inline'` can be dropped from
`style-src` if no page uses Svelte transitions.

### 6. Tests

- Rust router tests (`crates/autobahn-server/tests/web.rs`) keep covering
  `/inbox` for hidden projects, the Host check, non-GET 405 and the CSP,
  through the lists they already had. New:
  `inbox_lists_proposed_tasks_with_creator_and_excerpt` (rewritten to read
  the data block), `inbox_json_carries_the_page_data`,
  `inbox_json_refuses_a_disallowed_host_and_writes`,
  `the_app_assets_a_shell_links_are_embedded_and_cached_immutably`
  (content type, immutable caching, CSP, 403 with a bad Host, 404 or 401
  for an unknown asset and for `/inbox.html`),
  `a_shell_has_no_inline_script`,
  `a_proposed_title_with_html_reaches_the_inbox_escaped`. `/inbox` was
  dropped from `titles_and_names_render_escaped`, which checks askama's
  `&#60;` escaping; the new test covers it.
- Unit tests in `src/web/app.rs`: `ts_bindings_are_current`, the shell's
  escaping, a missing page, content types.
- vitest (`web/test/`), jsdom: `data.test.ts` (parsing the data block, a
  missing block, href encoding), `inbox.test.ts` (rows and links, HTML in a
  title and body rendered as text, the empty state, the shared header),
  `dist.test.ts` (each committed shell has one data marker and only
  `/assets/` scripts, no `<style>`, no `on*=` attributes).
- A rendered-page check in a real browser is not in CI. Playwright on the
  pi target needs a Chromium build for aarch64 and its system libraries,
  which `npx playwright install-deps` installs with root; the check runs as
  an unprivileged user. That is an infra change (follow-up below). For this change, headless Chrome on the development Mac rendered
  the page.

### 7. CI and release

- `.rack-ci.toml` gains `[checks.web]` on the pi target: `bash
  scripts/ci-web.sh`. The script runs eslint, prettier, svelte-check,
  vitest, the build, and the `web-dist/` comparison, each step even after
  one fails.
- The pi target's guest has no Node and its root is clean each run
  (brayniac/infra docs/guides/ci.md). The script uses `node` if it is the
  `.nvmrc` version; otherwise it downloads `node-v<version>-<os>-<arch>.tar.gz`
  from nodejs.org into `${XDG_CACHE_HOME:-$HOME/.cache}/autobahn-ci` and
  checks it against a sha256 recorded in the script (copied from that
  release's `SHASUMS256.txt`). Because the root is clean each run, every run
  downloads Node and runs `npm ci`; the infra task to put Node 26 in the
  image removes the download. Changing `.nvmrc` means updating the sums.
- The `lint` and `test` checks are unchanged and need no Node.
- Release (`.rack-release.sh`, cargo-deb): unchanged. The x86 release guest
  builds from the committed `web-dist/`; the `web` check on the tagged
  commit is what shows the build matches its source.

### 8. Chart.js and the heatmaps

Move Chart.js into the app as an npm dependency pinned to exactly 4.6.3,
when the usage pages are ported, and delete `static/` then. `npm ci`
checks the tarball's integrity hash from the lockfile, which replaces the
checksum test on the vendored file. Importing only the bar and line
controllers lets the bundler drop the rest of the 222 KB UMD build. The
heatmap SVG code in `static/charts.js` becomes a `Heatmap.svelte`
component; Svelte escapes text the way `textContent` does now.

Kept vendored in this change, because the pages that use them are still
askama pages.

### 9. Migration plan

One page per task. Each task adds `web/<page>.html` and its entry to
`vite.config.ts`, a `src/pages/<Page>.svelte`, the page's data structs in
`src/web/app.rs` (added to `bindings()` in its test), a `<page>.json`
endpoint where there is none, and router tests for 200, hidden-project
404, Host 403, non-GET 405 and escaping; it deletes the page's askama
template and template struct; and it keeps the URL. The shared CSS stays
in both `base.html` and `app.css` until `base.html` is deleted.

Markdown stays server-rendered. Task bodies, acceptance, handoffs, docs,
summaries and review findings go through `markdown::render` in Rust (raw
HTML escaped, unsafe link schemes replaced) and reach the app as an HTML
string field, which the component inserts with `{@html}`. That is the only
allowed use: eslint's `svelte/no-at-html-tags` is an error, and each use
disables it on that line with a comment naming the server function that
sanitized the string.

## Follow-up tasks

| Page | What it needs |
|---|---|
| `/activity` | Done in AB-166 ([entry](2026-12-10-web-ui-activity.md)): `ActivityData`, `/activity.json`. |
| `/p/KEY/about`, `/d/KEY/path` | Done in AB-167 ([entry](2026-12-10-web-ui-markdown-pages.md)): `AboutData`, `DocData`, `/p/KEY/about.json`, `/d.json/KEY/path`; the only two `{@html}` lines. |
| `/usage` | Done in AB-168 ([entry](2026-12-10-web-ui-usage.md)): `Report` and its parts in `api.ts`, `Usage.svelte`, `UsageChart.svelte` (both charts, tree-shaken Chart.js 4.6.3 from npm). Still to do, with `/p/KEY` (AB-170): delete `CHART_JS_PATH`, `CHARTS_JS_PATH` and the checksum test once no askama page loads them. |
| `/` | Done in AB-169 ([entry](2026-12-11-web-ui-overview.md)): `OverviewData`, `/overview.json`, `Overview.svelte`, `Heatmap.svelte`. `static/charts.js` is unchanged: `/p/KEY` still uses its heatmap code. |
| `/p/KEY` | Board, workstream legend and `?ws=` filter, usage section, activity, docs. The largest page; `workstream_colors` stays in Rust and the JSON carries the palette index. |
| `/t/KEY-N` | Task page: markdown fields as server HTML, attempts with usage, history. |
| Last | Delete `templates/web/`, `base.html`, `scripts.html`, `static/`, askama from `Cargo.toml`, and the error template (an `error.html` shell for 403/404/500 or a plain text body); drop `'unsafe-inline'` from `style-src` if nothing needs it. |

Infra task (brayniac/infra, not done here): Node 26 in the pi baseline, so
`scripts/ci-web.sh` finds it instead of downloading; and, for a browser
check in CI, Playwright's Chromium and its system libraries on a target
(the pi or the x86 guest image). With those, a Playwright test can start
the server binary with a seeded database and load each page.

## Ruled out

See each decision above. Also: server-side rendering of the Svelte pages
(SvelteKit or Svelte's `render` in a Node process) would need Node at run
time, which the owner's constraint (a self-contained binary) rules out.

## Verification

Commands run on the development Mac (macOS, Node 26.15.0, npm 11.21.3):

- `cargo test -p autobahn-server --test web`: 52 passed.
- `bash scripts/ci-web.sh` with Node 22.18 first on `PATH`: it downloaded
  Node 26.15.0, the sha256 matched, then eslint, prettier, svelte-check
  (0 errors), vitest (9 passed), the build, and "web-dist matches the
  source"; exit 0.
- No Node: `cargo build --locked -p autobahn-server` and `cargo test
  --locked -p autobahn-server --test web` with a `PATH` holding no `node`.
- Headless Chrome (`--headless=new --dump-dom` and `--screenshot`) against
  the test world's router: the inbox table drew with the header, the title
  `Read the caching paper <u>t-proposed</u>` showed as text, and Chrome's
  log had no CSP message. Not checked in another browser.
- Not checked: that the Vite build on the pi (Linux, aarch64) produces the
  same bytes as on macOS. The `web` check on the first pull request is the
  first run there; if it reports a mismatch, the build is not
  platform-independent and the decision in 2 needs revisiting.

Mutations, each applied, run, and restored:

| Mutation | Fails |
|---|---|
| `safe_json` stops escaping `<` | `a_proposed_title_with_html_reaches_the_inbox_escaped`, `inbox_json_carries_the_page_data`, `html_in_titles_and_names_reaches_the_json_escaped`, unit `the_shell_escapes_the_data_and_fills_the_marker` |
| The inbox keeps hidden projects' proposed tasks | `inbox_lists_proposed_tasks_with_creator_and_excerpt`, `inbox_json_carries_the_page_data`, `an_exclusion_survives_a_project_rename` |
| `style-src 'self'` removed from the CSP | `every_ui_response_carries_the_script_csp`, `the_app_assets_…_cached_immutably` |
| No `cache-control` on `/assets/` | `the_app_assets_…_cached_immutably` |
| An inline `<script>` added to `web-dist/inbox.html` | `a_shell_has_no_inline_script`; vitest `dist.test.ts` |
| `{@html i.title}` in `Inbox.svelte` | eslint `svelte/no-at-html-tags`; vitest "renders HTML in titles and bodies as text" |
| `Inbox.svelte` text changed without rebuilding | `ci-web.sh`'s `web-dist` comparison (exit 1); also the vitest empty-state test |
| `#[serde(rename = "created_by")]` on `InboxItem::creator` | `ts_bindings_are_current`; after regenerating, svelte-check fails on `Inbox.svelte` and `inbox.test.ts` |
| `assets()` also tries `asset(&file)`, so `/assets/inbox.html` serves the shell | `the_app_assets_…_cached_immutably` (`/assets/inbox.html: 200`) |
