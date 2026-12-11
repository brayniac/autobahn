# Vendored scripts for the web UI

autobahn-server serves these files from the binary (`include_bytes!` in
`src/web/usage.rs`) at `/static/<file>`; `charts.js` is at
`/static/charts-<server version>.js` (`CHARTS_JS_PATH`), so a release that
changes it changes its URL. Both are served with
`cache-control: public, max-age=31536000, immutable`. The pages load nothing
from a CDN, and there is no Node toolchain or build step.

| File | What | Source | Licence |
|---|---|---|---|
| `chart-4.6.3.umd.min.js` | Chart.js 4.6.3, the UMD build | `dist/chart.umd.min.js` in the npm tarball <https://registry.npmjs.org/chart.js/-/chart.js-4.6.3.tgz> | MIT, `LICENSE-chart.js.md` (copied from the same tarball) |
| `charts.js` | autobahn's own script, now loaded only by `/p/KEY`: the calendar heatmaps, and the Chart.js bar and line charts | written for autobahn (AB-158) | the repository's licence |

The Chart.js file is byte-identical to the one in the tarball.

- npm tarball integrity (`sha512`, as the registry reports it):
  `sha512-KbF9XJ3USE/eqhh5yNJh5fNIu/yDtVabYaNk2SueG86wpmN4XPAp+EAiOsTMQWdvnhUEDfvqd3RJuM37cWEKXg==`
- chart-4.6.3.umd.min.js sha256: `aa7281a46b2bee72d57d87f710ff7d4e085b6c44681b0eb79556dd2513c96ea8`

`tests/web.rs` reads the sha256 from the line above and compares it with the
bytes the server serves, so a changed file fails the test until this line
changes too.

## Updating Chart.js

1. Find the version and its tarball:
   `curl -s https://registry.npmjs.org/chart.js | jq -r '.["dist-tags"].latest'`, then
   `curl -s https://registry.npmjs.org/chart.js/<version> | jq -r .dist.tarball,.dist.integrity`.
2. Download the tarball into an empty directory and check it against the
   integrity value: `echo "sha512-$(openssl dgst -sha512 -binary chart.js-<version>.tgz | base64)"`.
3. Extract it and copy `package/dist/chart.umd.min.js` to
   `chart-<version>.umd.min.js` here, and `package/LICENSE.md` over
   `LICENSE-chart.js.md`. Delete the old file.
4. Check that the new build still inserts no HTML and evaluates no strings,
   so the CSP (`script-src 'self'`, no `'unsafe-eval'`) holds and labels stay
   text: `grep -c 'innerHTML\|new Function\|eval(' chart-<version>.umd.min.js`
   should print 0.
5. Update the file name in `CHART_JS_PATH` and `include_bytes!` in
   `src/web/usage.rs`, the sha256 above (`shasum -a 256 <file>`), the
   integrity line, and the table.
6. Update `chart.js` in `web/package.json` to the same exact version
   (`npm install --save-exact chart.js@<version>` in `web/`) and rebuild
   `web-dist` (`npm run build`), which `/usage` bundles.
7. Run `cargo test -p autobahn-server --test web` and look at `/usage`, `/`
   and a project page in a browser.
