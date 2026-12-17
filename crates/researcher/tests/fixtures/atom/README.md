# arXiv Atom API captures

Raw responses from `https://export.arxiv.org/api/query`, captured 2026-12-17
with `curl -sS -D - -H 'User-Agent: researcher/0.9.5'`. Each file starts with a
`# received` UTC timestamp and `# url`, then the HTTP response headers, then
the Atom 1.0 XML body. Parser tests strip everything before `<?xml`.

| File | Request |
|---|---|
| `atom_id_list_2026-12-17.txt` | `id_list=2612.25151,2612.25159,2612.25519,2612.25560,2010.06356,1407.0950,2409.05706,2612.25184,cs/0701001,cs/0701004&max_results=20`. HTTP 200, 10 `<entry>` elements: the 8 papers from the RSS fixture plus two old-style IDs (`cs/0701001v1` and `cs/0701004v4`). |
| `atom_empty_2026-12-17.txt` | `id_list=9999.99999&max_results=10`. HTTP 200, `opensearch:totalResults` = `0`, zero `<entry>` elements. |
| `atom_error_malformed_id_2026-12-17.txt` | `id_list=not-an-id&max_results=10`. HTTP 400, one error `<entry>` whose `<id>` is `https://arxiv.org/api/errors#incorrect_id_format_for_not-an-id` and `<title>` is `Error`. |

## What the captures show

### Capture checklist

- **Is there a terminal state, or does output just stop?** Single-page response
  per `id_list` request when `max_results >= len(id_list)`. The feed carries
  `opensearch:totalResults`, `opensearch:startIndex`, and
  `opensearch:itemsPerPage`. An unknown ID produces `totalResults = 0` and zero
  `<entry>` elements (HTTP 200).
- **Does state change once, or repeat as a heartbeat?** Query-driven on demand
  (`age: 0`, `x-cache: MISS`). Each batch request returns the current metadata
  snapshot for the requested IDs.
- **Is casing consistent?** All XML tag names in the Atom and `arxiv`
  namespaces are lowercase (`id`, `title`, `updated`, `published`, `summary`,
  `category`, `author`, `name`, `arxiv:primary_category`, `arxiv:comment`,
  `arxiv:doi`, `arxiv:journal_ref`), whereas OpenSearch tags use camelCase
  (`opensearch:totalResults`, `opensearch:startIndex`,
  `opensearch:itemsPerPage`).
- **Does the response shape differ between entries or versions?**
  - **Entry order is NOT the request `id_list` order:** requesting
    `2612.25151,...,cs/0701004` returned `cs/0701004v4` first. Callers must
    index results by unversioned ID rather than position.
  - **`<id>` uses `http://` (not `https://`)** even when queried over HTTPS:
    `http://arxiv.org/abs/2612.25151v1` and `http://arxiv.org/abs/cs/0701004v4`,
    while `<link rel="alternate">` uses `https://`. The parser accepts both
    `http://` and `https://` prefixes.
  - **Old-style IDs contain a slash:** `http://arxiv.org/abs/cs/0701001v1`
    yields unversioned `id = "cs/0701001"` and `latest_version = Some("v1")`;
    `http://arxiv.org/abs/cs/0701004v4` yields `id = "cs/0701004"` and
    `latest_version = Some("v4")`.
  - **`<published>` and `<updated>`** are RFC 3339 UTC timestamps (`Z` suffix).
    `<published>` is the v1 submission time; `<updated>` is the latest
    version's posting time (e.g. `1407.0950v5`: `published` `2014-07-03T15:29:40Z`,
    `updated` `2026-12-16T09:52:50Z`).
  - **`<arxiv:primary_category term="..."/>`** gives the primary category;
    `<category term="..." scheme="http://arxiv.org/schemas/atom"/>` repeats for
    all categories (without alias expansion: `2612.25159` has `eess.SY`, `cs.LG`
    without `cs.SY`, whereas RSS included `cs.SY`).
  - **`<author><name>...</name></author>`** repeats once per author with
    decoded UTF-8 names (e.g. `Khoa Lê` where RSS had `Khoa L\^e`) and without
    the parenthetical affiliations RSS sometimes carries.
  - **`<arxiv:comment>`** is optional (`2010.06356v1` has none; the other 9
    entries have one).
  - **License is absent:** Atom entries do not carry a license element (unlike
    OAI-PMH `<license>` and RSS `<dc:rights>`).
  - **Entities and whitespace:** `<summary>` and `<title>` carry XML entities
    (`&lt;`, `&gt;`, `&amp;`) and can contain embedded newlines/indentation.
  - **Query encoding:** Probed live on 2026-12-17 with
    `id_list=2612.25151%2Ccs%2F0701001&max_results=10`: `export.arxiv.org`
    accepts percent-encoded commas and slashes (HTTP 200, `totalResults = 2`,
    both entries returned).
- **Do any values freeze or lie?**
  - `<updated>` reflects the last version upload, NOT a later cross-list
    announcement: `2010.06356v1` was cross-listed into `cs` on 2026-12-17, yet
    its Atom `<updated>` is `2020-10-05T02:13:29Z`. When enriching an RSS item
    announced on `pubDate`, callers must not let an older Atom `updated` date
    prevent updating a previously stored row.
- **Are there sub-second pulses?** No.
- **What does it report on error?** Malformed `id_list` returns HTTP 400 with
  an Atom `<feed>` containing a single error `<entry>` whose `<id>` starts with
  `https://arxiv.org/api/errors#` (or `http://arxiv.org/api/errors#`) and whose
  `<summary>` holds the error message. Historically the API has also returned
  such error entries with HTTP 200 on some bad queries, so the parser treats
  any `/api/errors#` entry as a parse error.

## Not captured

- HTTP 429 / 503 rate-limit responses with or without `Retry-After` (the live
  requests were paced >= 4 s apart and returned HTTP 200). Retry and backoff
  behaviour is verified against an in-process mock HTTP server.
- An Atom `<entry>` whose `<id>` lacks a `vN` version suffix; handled and
  covered by synthetic unit tests.
